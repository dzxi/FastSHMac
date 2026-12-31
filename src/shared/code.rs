fn strip_rust_visibility(s: &str) -> &str {
    if let Some(after) = s.strip_prefix("pub(") {
        if let Some(close) = after.find(')') {
            return after[close + 1..].trim_start();
        }
    }
    if let Some(after) = s.strip_prefix("pub") {
        if after.starts_with(char::is_whitespace) {
            return after.trim_start();
        }
    }
    s
}

fn has_outline_rules(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "py"
            | "pyi"
            | "rb"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "luau"
            | "lua"
            | "go"
            | "c"
            | "cpp"
            | "cc"
            | "h"
            | "hpp"
            | "cs"
            | "java"
            | "kt"
            | "kts"
            | "md"
            | "markdown"
    )
}

fn is_markdown_ext(ext: &str) -> bool {
    matches!(ext, "md" | "markdown")
}

fn strip_leading_keywords<'a>(mut s: &'a str, keywords: &[&str]) -> &'a str {
    loop {
        let mut stripped = false;
        for kw in keywords {
            if let Some(after) = s.strip_prefix(kw) {
                if after.starts_with(char::is_whitespace) {
                    s = after.trim_start();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            return s;
        }
    }
}

/// Consumes one balanced delimiter group (`[...]`, `(...)`, `<...>`) while respecting
/// C-family string literals (including C# verbatim `@"` / raw `"""`), char literals, and comments.
fn cfamily_group_tail(s: &str, open: u8, close: u8) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut depth = 1;
    let mut i = 1;
    while i < bytes.len() {
        let byte = bytes[i];
        i += 1;
        match byte {
            b if b == open => depth += 1,
            b if b == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[i..]);
                }
            }
            b'/' if bytes.get(i) == Some(&b'/') => return None,
            b'/' if bytes.get(i) == Some(&b'*') => {
                i += 1;
                i += s[i..].find("*/")? + 2;
            }
            b'"' | b'\'' => {
                let verbatim = byte == b'"'
                    && bytes[..i - 1]
                        .iter()
                        .rev()
                        .take_while(|&&b| b == b'$' || b == b'@')
                        .any(|&b| b == b'@');
                if !verbatim && byte == b'"' && bytes[i..].starts_with(b"\"\"") {
                    let start = i - 1;
                    i += bytes[i..].iter().take_while(|&&b| b == b'"').count();
                    let delimiter = &s[start..i];
                    i += s[i..].find(delimiter)? + delimiter.len();
                    continue;
                }
                while let Some(&next) = bytes.get(i) {
                    i += 1;
                    if next == byte {
                        if !verbatim || bytes.get(i) != Some(&byte) {
                            break;
                        }
                        i += 1;
                    } else if !verbatim && next == b'\\' {
                        i += 1;
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn cfamily_ident_tail(s: &str) -> Option<&str> {
    static IDENT: std::sync::OnceLock<grep_regex::RegexMatcher> = std::sync::OnceLock::new();
    let ident = IDENT.get_or_init(|| {
        RegexMatcherBuilder::new()
            .build(r"^@?[_\p{L}\p{Nl}][\w\p{Cf}]*")
            .unwrap()
    });
    let end = ident.find(s.as_bytes()).ok()??.end();
    Some(&s[end..])
}

fn strip_at_annotations(mut s: &str) -> &str {
    while let Some(after_at) = s.strip_prefix('@') {
        // Do not strip Java `@interface` declaration keyword.
        if after_at
            .strip_prefix("interface")
            .is_some_and(|t| t.starts_with(char::is_whitespace))
        {
            break;
        }
        let Some(mut tail) = cfamily_ident_tail(after_at) else {
            break;
        };
        while let Some(after_dot) = tail.strip_prefix('.') {
            let Some(next_tail) = cfamily_ident_tail(after_dot) else {
                break;
            };
            tail = next_tail;
        }
        let tail_trim = tail.trim_start();
        if tail_trim.starts_with('(') {
            let Some(after_paren) = cfamily_group_tail(tail_trim, b'(', b')') else {
                break;
            };
            s = after_paren.trim_start();
        } else {
            s = tail_trim;
        }
    }
    s
}

fn cs_delegate_parameter_list(s: &str) -> Option<&str> {
    let mut rest = strip_leading_keywords(s, &["ref", "readonly"]);
    rest = if rest.starts_with('(') {
        cfamily_group_tail(rest, b'(', b')')
    } else {
        cfamily_ident_tail(rest)
    }?;
    loop {
        rest = rest.trim_start();
        rest = match rest.as_bytes().first() {
            Some(b'<') => cfamily_group_tail(rest, b'<', b'>'),
            Some(b'[') => cfamily_group_tail(rest, b'[', b']'),
            Some(b'?' | b'*') => Some(&rest[1..]),
            Some(b'.') => cfamily_ident_tail(rest[1..].trim_start()),
            Some(b':') => cfamily_ident_tail(rest.strip_prefix("::")?.trim_start()),
            _ => break,
        }?;
    }
    let after_name = cfamily_ident_tail(rest)?.trim_start();
    if after_name.starts_with('<') {
        cfamily_group_tail(after_name, b'<', b'>').map(str::trim_start)
    } else {
        Some(after_name)
    }
}

fn is_cs_declaration(line: &str, known_csharp: bool) -> bool {
    const CS_MODS: &[&str] = &[
        "public", "internal", "protected", "private", "static", "sealed", "abstract", "partial",
        "readonly", "unsafe", "file", "new", "ref",
    ];
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") {
        return false;
    }
    if line.len() - trimmed.len() > 8 {
        return false;
    }
    let mut declaration = trimmed;
    while declaration.starts_with('[') {
        let Some(tail) = cfamily_group_tail(declaration, b'[', b']') else {
            return false;
        };
        declaration = tail.trim_start();
    }
    let body = strip_leading_keywords(declaration, CS_MODS);
    let Some((keyword, rest)) = body.split_once(char::is_whitespace) else {
        return false;
    };
    let rest = rest.trim_start();
    let mut name = rest;
    match keyword {
        "namespace" if body == declaration => {}
        "class" | "struct" | "enum" | "interface" => {}
        "delegate" => {
            return cs_delegate_parameter_list(rest).is_some_and(|params| {
                params.starts_with('(') || (params.is_empty() && (known_csharp || trimmed != body))
            });
        }
        "record" => {
            let (kind, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if matches!(kind, "class" | "struct") {
                name = tail.trim_start();
            }
        }
        _ => return false,
    }
    let Some(tail) = cfamily_ident_tail(name) else {
        return false;
    };
    let tail = tail.trim_start();
    if tail.is_empty() {
        return known_csharp || keyword != "record" || trimmed != body || name != rest;
    }
    tail.starts_with(['{', ';', '(', '<', ':'])
        || tail.starts_with("//")
        || tail.starts_with("/*")
        || (keyword == "namespace" && tail.starts_with('.'))
        || tail
            .strip_prefix("where")
            .is_some_and(|s| s.starts_with(char::is_whitespace))
}

fn is_java_declaration(line: &str) -> bool {
    const JAVA_MODS: &[&str] = &[
        "public", "protected", "private", "static", "final", "abstract", "sealed", "non-sealed",
        "strictfp", "synchronized", "native", "default",
    ];
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return false;
    }
    if line.len() - trimmed.len() > 8 {
        return false;
    }
    let decl = strip_at_annotations(trimmed);
    let body = strip_leading_keywords(decl, JAVA_MODS);
    let Some((keyword, rest)) = body.split_once(char::is_whitespace) else {
        return false;
    };
    let rest = rest.trim_start();
    match keyword {
        "package" if body == decl => cfamily_ident_tail(rest).is_some(),
        "class" | "interface" | "enum" | "record" | "@interface" => {
            let Some(tail) = cfamily_ident_tail(rest) else {
                return false;
            };
            let tail = tail.trim_start();
            tail.is_empty()
                || tail.starts_with(['{', '(', '<'])
                || tail.starts_with("//")
                || tail.starts_with("/*")
                || tail.starts_with("extends ")
                || tail.starts_with("implements ")
                || tail.starts_with("permits ")
        }
        _ => false,
    }
}

fn is_kotlin_declaration(line: &str) -> bool {
    const KT_MODS: &[&str] = &[
        "public", "private", "protected", "internal", "open", "final", "abstract", "sealed",
        "data", "enum", "inner", "value", "annotation", "expect", "actual", "external", "inline",
        "suspend", "override", "operator", "infix", "tailrec", "companion",
    ];
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return false;
    }
    if line.len() - trimmed.len() > 8 {
        return false;
    }
    let decl = strip_at_annotations(trimmed);
    let body = strip_leading_keywords(decl, KT_MODS);
    let Some((keyword, rest)) = body.split_once(char::is_whitespace) else {
        return false;
    };
    let rest = rest.trim_start();
    match keyword {
        "package" if body == decl => cfamily_ident_tail(rest).is_some(),
        "class" | "interface" | "object" | "fun" | "typealias" => {
            // Kotlin generic functions may start with `<T> funName(...)`.
            let after_gen = if keyword == "fun" && rest.starts_with('<') {
                cfamily_group_tail(rest, b'<', b'>').map(str::trim_start)
            } else {
                Some(rest)
            };
            after_gen.and_then(cfamily_ident_tail).is_some()
        }
        _ => false,
    }
}

/// Byte length of the identifier at the start of `s` (`foo`, `_bar2`, `Baz`), if there is one.
fn leading_ident_len(s: &str) -> Option<usize> {
    let first = s.chars().next()?;
    if !(first.is_alphabetic() || first == '_') {
        return None;
    }
    Some(
        s.find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(s.len()),
    )
}

/// Consumes the method name that follows `def ` and returns the rest of the line, or `None`
/// when no real method name is there (`def: see glossary`, `def 3 things`, `def -- note`).
/// Accepts what Ruby and Python can declare: `foo`, `foo?`, `foo!`, `foo=`, a receiver
/// (`self.foo`, `Config.load`) and Ruby operator methods (`==`, `<=>`, `[]=`, `+@`, ...).
/// The name must end the line or be followed by a space, `(` or `;`.
fn def_method_name_tail(s: &str) -> Option<&str> {
    // Longest spellings first, so `[]=` is not read as `[]` followed by `=`.
    const OPERATORS: &[&str] = &[
        "[]=", "<=>", "===", "[]", "==", "=~", "!=", "!~", "**", "<<", ">>", "<=", ">=", "+@",
        "-@", "+", "-", "*", "/", "%", "<", ">", "&", "|", "^", "~", "!", "`",
    ];
    let named = match leading_ident_len(s) {
        // `self.build` / `Config.load`: the identifier was the receiver.
        Some(n) if s[n..].starts_with('.') => &s[n + 1..],
        _ => s,
    };
    let rest = if let Some(n) = leading_ident_len(named) {
        let after = &named[n..];
        match after.as_bytes() {
            [b'?' | b'!', ..] => &after[1..],
            // Setter `name=`; `name ==`, `name =~` and `name =>` are not method names.
            [b'='] => &after[1..],
            [b'=', next, ..] if !matches!(*next, b'=' | b'~' | b'>') => &after[1..],
            _ => after,
        }
    } else {
        let op = OPERATORS.iter().find(|op| named.starts_with(**op))?;
        &named[op.len()..]
    };
    (rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || c == '(' || c == ';'))
        .then_some(rest)
}

/// Consumes a Ruby constant path (`Foo`, `Foo::Bar`) and returns what follows it.
fn ruby_const_name_tail(s: &str) -> Option<&str> {
    let mut rest = s;
    loop {
        if !rest.chars().next()?.is_uppercase() {
            return None;
        }
        rest = &rest[leading_ident_len(rest)?..];
        match rest.strip_prefix("::") {
            Some(after) if after.chars().next().is_some_and(char::is_uppercase) => rest = after,
            _ => return Some(rest),
        }
    }
}

/// Ruby skeleton lines: `class` / `module` declarations and `def` methods, including
/// singleton `def self.x`, operator methods and `private def x`.
fn is_ruby_declaration(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return false;
    }
    // Ruby nests two spaces per level: module > module > class > def lands at 6.
    if line.len() - trimmed.len() > 6 {
        return false;
    }
    let decl = strip_leading_keywords(
        trimmed,
        &["private", "protected", "public", "module_function"],
    );
    let Some((keyword, rest)) = decl.split_once(char::is_whitespace) else {
        return false;
    };
    let rest = rest.trim_start();
    match keyword {
        // After the name only a superclass (`< Base`), `;` or a comment may follow, so
        // `class << self` and prose such as "class Action is next" are not declarations.
        "class" | "module" => ruby_const_name_tail(rest).is_some_and(|tail| {
            let tail = tail.trim_start();
            tail.is_empty() || tail.starts_with(['<', ';', '#'])
        }),
        "def" => def_method_name_tail(rest).is_some(),
        _ => false,
    }
}

/// True for a `def` / `async def` line whose `def` is not followed by a method name.
#[cfg(windows)]
fn is_def_without_method_name(line: &str) -> bool {
    let trimmed = line.trim_start();
    let after_async = trimmed
        .strip_prefix("async ")
        .map_or(trimmed, str::trim_start);
    after_async
        .strip_prefix("def ")
        .is_some_and(|rest| def_method_name_tail(rest.trim_start()).is_none())
}

fn is_markdown_heading(line: &str) -> bool {
    // CommonMark: only up to 3 leading *spaces*; a tab-indented `#` is a code block.
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 || !trimmed.starts_with('#') {
        return false;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    let rest = &trimmed[hashes..];
    rest.starts_with([' ', '\t']) && !rest.trim().is_empty()
}

pub(crate) fn is_outline_line(ext: &str, line: &str) -> bool {
    if is_markdown_ext(ext) {
        return is_markdown_heading(line);
    }
    if ext == "cs" {
        return is_cs_declaration(line, true);
    }
    if ext == "java" {
        return is_java_declaration(line);
    }
    if matches!(ext, "kt" | "kts") {
        return is_kotlin_declaration(line);
    }
    if ext == "rb" {
        return is_ruby_declaration(line);
    }
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("--") {
        return false;
    }
    let indent = line.len() - trimmed.len();
    match ext {
        "rs" => {
            if indent > 4 {
                return false;
            }
            let after_vis = strip_rust_visibility(trimmed);
            !after_vis.starts_with("use ")
                && (after_vis.starts_with("fn ")
                    || after_vis.starts_with("async fn ")
                    || after_vis.starts_with("unsafe fn ")
                    || after_vis.starts_with("const fn ")
                    || after_vis.starts_with("async unsafe fn ")
                    || after_vis.starts_with("const unsafe fn ")
                    || after_vis.starts_with("extern ")
                    || after_vis.starts_with("struct ")
                    || after_vis.starts_with("enum ")
                    || after_vis.starts_with("trait ")
                    || after_vis.starts_with("unsafe trait ")
                    || after_vis.starts_with("impl ")
                    || after_vis.starts_with("impl<")
                    || after_vis.starts_with("unsafe impl ")
                    || after_vis.starts_with("unsafe impl<")
                    || after_vis.starts_with("mod ")
                    || after_vis.starts_with("const ")
                    || after_vis.starts_with("static ")
                    || after_vis.starts_with("type ")
                    || after_vis.starts_with("macro_rules! "))
        }
        "py" | "pyi" => {
            indent <= 4
                && (trimmed.starts_with("def ")
                    || trimmed.starts_with("async def ")
                    || trimmed.starts_with("class "))
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            indent <= 4
                && (trimmed.starts_with("export ")
                    || trimmed.starts_with("function ")
                    || trimmed.starts_with("async function ")
                    || trimmed.starts_with("class ")
                    || trimmed.starts_with("interface ")
                    || trimmed.starts_with("type ")
                    || trimmed.starts_with("enum ")
                    || trimmed.starts_with("const ") && trimmed.contains("=>"))
        }
        "luau" | "lua" => {
            indent <= 4
                && (trimmed.starts_with("local function ")
                    || trimmed.starts_with("function ")
                    || trimmed.starts_with("export type ")
                    || trimmed.starts_with("type "))
        }
        "go" => {
            indent == 0 && (trimmed.starts_with("func ") || trimmed.starts_with("type "))
        }
        "c" | "cpp" | "cc" | "h" | "hpp" => {
            indent == 0
                && (trimmed.starts_with("class ")
                    || trimmed.starts_with("struct ")
                    || trimmed.starts_with("enum ")
                    || trimmed.starts_with("namespace ")
                    || (!trimmed.starts_with('#') && trimmed.contains('(') && (trimmed.ends_with('{') || trimmed.ends_with(')'))))
        }
        _ => {
            indent == 0
                && (trimmed.starts_with("fn ")
                    || trimmed.starts_with("def ")
                    || trimmed.starts_with("class ")
                    || trimmed.starts_with("function ")
                    || trimmed.starts_with("struct "))
        }
    }
}

enum SliceTarget<'a> {
    LineRanges(&'a str, Vec<(usize, usize)>),
    Symbol(&'a str, &'a str),
}

/// One `start-end`, `start-` (50 lines on) or `line` (± `default_ctx`) selector, as 1-based
/// inclusive line numbers.
fn parse_slice_range(seg: &str, default_ctx: usize) -> Option<(usize, usize)> {
    if let Some((a, b)) = seg.split_once('-') {
        let s = a.trim().parse::<usize>().ok()?.max(1);
        let e = if b.trim().is_empty() {
            s.saturating_add(50)
        } else {
            b.trim().parse::<usize>().ok()?.max(s)
        };
        Some((s, e))
    } else {
        let center = seg.trim().parse::<usize>().ok()?.max(1);
        Some((
            center.saturating_sub(default_ctx).max(1),
            center.saturating_add(default_ctx),
        ))
    }
}

/// Splits `file:ranges` into the file and its line ranges. `ranges` is one selector or a
/// comma-separated list (`file:1-5,10-15,40`), so several parts of one file cost one read.
fn parse_slice_spec(spec: &str, default_ctx: usize) -> Option<(&str, Vec<(usize, usize)>)> {
    // The LAST colon separates the ranges, so Windows paths like `C:/foo/bar.rs:10-20` work.
    // Everything before it is the file name, taken literally: `issue#12.txt:1-5` and
    // `a,b.txt:3` name the files `issue#12.txt` and `a,b.txt`.
    let colon = spec.rfind(':')?;
    let path_part = &spec[..colon];
    let range_part = &spec[colon + 1..];
    if range_part.is_empty() || path_part.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    for seg in range_part.split(',') {
        // An empty selector (`file:1-5,` or `file:1-5,,9`) is a typo, not "nothing".
        ranges.push(parse_slice_range(seg, default_ctx)?);
    }
    Some((path_part, ranges))
}

fn parse_slice_target(spec: &str, default_ctx: usize) -> Option<SliceTarget<'_>> {
    if let Some((path, ranges)) = parse_slice_spec(spec, default_ctx) {
        return Some(SliceTarget::LineRanges(path, ranges));
    }
    let hash = spec.rfind('#')?;
    let path_part = &spec[..hash];
    let sym_part = spec[hash + 1..].trim();
    if path_part.is_empty()
        || sym_part.is_empty()
        || sym_part.contains(['/', '\\'])
    {
        return None;
    }
    Some(SliceTarget::Symbol(path_part, sym_part))
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn take_leading_ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let bytes = s.as_bytes();
    if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return None;
    }
    let mut end = 1;
    while end < bytes.len() && is_ident_char(bytes[end]) {
        end += 1;
    }
    Some(&s[..end])
}

fn slugify_heading(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn markdown_heading_info(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim();
    if title.is_empty() {
        None
    } else {
        Some((level, title))
    }
}

fn extract_decl_names(ext: &str, line: &str) -> Vec<String> {
    let mut names = Vec::new();
    if is_markdown_ext(ext) {
        if let Some((_, title)) = markdown_heading_info(line) {
            names.push(title.to_string());
        }
        return names;
    }
    let trimmed = line.trim();
    let mut s = strip_rust_visibility(trimmed);
    let is_js_ts = matches!(ext, "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs");
    let is_c_family = matches!(ext, "c" | "cpp" | "cc" | "h" | "hpp" | "java" | "cs");
    let is_kotlin = matches!(ext, "kt" | "kts");
    // Strip common leading modifiers across Rust/TS/JS/Python/Java/C#/Kotlin/C++
    // Note: `const` and `static` are NOT unconditionally stripped here because in JS/TS/Rust
    // they introduce named value/arrow-function bindings (`export const fun = (...) => {`,
    // `pub const MAX: usize = 1;`, `pub static X: usize = 1;`).
    const MODS: &[&str] = &[
        "export", "default", "public", "private", "protected", "internal", "async", "unsafe",
        "extern", "abstract", "final", "sealed", "override", "virtual", "partial", "readonly",
        "data", "open", "inline", "suspend", "operator", "infix", "declare", "pub", "local",
    ];
    loop {
        let mut advanced = false;
        for m in MODS {
            if let Some(rest) = s.strip_prefix(m) {
                if rest.starts_with(char::is_whitespace) {
                    s = rest.trim_start();
                    advanced = true;
                    break;
                }
            }
        }
        if advanced {
            continue;
        }
        // Strip `const` / `static` ONLY when acting as a modifier before another modifier/keyword
        // (e.g. Rust `const fn`, `const unsafe fn`, Java/C#/C++ `static void foo()`).
        if let Some(rest) = s.strip_prefix("const") {
            if rest.starts_with(char::is_whitespace) {
                let after = rest.trim_start();
                let is_mod = is_c_family
                    || after.starts_with("fn ")
                    || after.starts_with("unsafe ")
                    || after.starts_with("extern ")
                    || after.starts_with("async ");
                if is_mod {
                    s = after;
                    continue;
                }
            }
        }
        if let Some(rest) = s.strip_prefix("static") {
            if rest.starts_with(char::is_whitespace) {
                let after = rest.trim_start();
                let is_mod = is_c_family || is_js_ts;
                if is_mod {
                    s = after;
                    continue;
                }
            }
        }
        break;
    }
    // Strip leading Rust extern ABI like `"C" `
    if s.starts_with('"') {
        if let Some(end_q) = s[1..].find('"') {
            s = s[end_q + 2..].trim_start();
        }
    }
    // Go method receiver or function: `func (r *Recv) Name(...)` / `func Name(...)`
    // Require whitespace or `(` after `func` so JS/TS `function foo` does not match here.
    if let Some(rest) = s.strip_prefix("func") {
        if rest.starts_with(char::is_whitespace) || rest.starts_with('(') {
            let rest = rest.trim_start();
            if rest.starts_with('(') {
                if let Some(close) = rest.find(')') {
                    if let Some(name) = take_leading_ident(&rest[close + 1..]) {
                        names.push(name.to_string());
                        return names;
                    }
                }
            }
            if let Some(name) = take_leading_ident(rest) {
                names.push(name.to_string());
                return names;
            }
        }
    }
    // Rust `impl<T> Trait for Type<T>` or `impl Type`
    if let Some(rest) = s.strip_prefix("impl") {
        if rest.starts_with(char::is_whitespace) || rest.starts_with('<') {
            let mut after = rest.trim_start();
            if after.starts_with('<') {
                let mut depth = 0usize;
                for (idx, b) in after.bytes().enumerate() {
                    if b == b'<' {
                        depth += 1;
                    } else if b == b'>' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            after = after[idx + 1..].trim_start();
                            break;
                        }
                    }
                }
            }
            if let Some(for_pos) = after.find(" for ") {
                if let Some(t) = take_leading_ident(&after[for_pos + 5..]) {
                    names.push(t.to_string());
                }
            }
            if let Some(t) = take_leading_ident(after) {
                if !names.iter().any(|n| n == t) {
                    names.push(t.to_string());
                }
            }
            return names;
        }
    }
    // Rust `static [mut] NAME: ...`
    if ext == "rs" {
        if let Some(rest) = s.strip_prefix("static") {
            if rest.starts_with(char::is_whitespace) {
                let mut after = rest.trim_start();
                if let Some(m) = after.strip_prefix("mut") {
                    if m.starts_with(char::is_whitespace) {
                        after = m.trim_start();
                    }
                }
                if let Some(name) = take_leading_ident(after) {
                    names.push(name.to_string());
                    return names;
                }
            }
        }
    }
    // Keyword-led declarations: fn, def, class, struct, enum, trait, interface, type, mod, function,
    // object, record, typealias, const, let, var, namespace, package, macro_rules! (and Kotlin `fun`).
    const DECL_KWS: &[&str] = &[
        "fn", "def", "class", "struct", "enum", "trait", "interface", "type", "mod", "function",
        "object", "record", "typealias", "const", "let", "var", "namespace", "package",
        "macro_rules!",
    ];
    if is_kotlin {
        if let Some(rest) = s.strip_prefix("fun") {
            if rest.starts_with(char::is_whitespace) || rest.starts_with('<') {
                let mut after = rest.trim_start();
                if after.starts_with('<') {
                    if let Some(gt) = after.find('>') {
                        after = after[gt + 1..].trim_start();
                    }
                }
                if let Some(name) = take_leading_ident(after) {
                    names.push(name.to_string());
                    return names;
                }
            }
        }
    }
    for kw in DECL_KWS {
        if let Some(rest) = s.strip_prefix(kw) {
            if kw.ends_with('!') || rest.starts_with(char::is_whitespace) || rest.starts_with('<') {
                let after = rest.trim_start();
                if let Some(name) = take_leading_ident(after) {
                    names.push(name.to_string());
                    return names;
                }
            }
        }
    }
    // Fallback for C/C++/Java/C#/TS class methods like `ReturnType methodName(...) {`
    if let Some(paren) = s.find('(') {
        let before = s[..paren].trim_end();
        // Strip generic `<...>` right before `(`
        let before = if before.ends_with('>') {
            before
                .rfind('<')
                .map(|i| before[..i].trim_end())
                .unwrap_or(before)
        } else {
            before
        };
        let bytes = before.as_bytes();
        let mut end = bytes.len();
        while end > 0 && is_ident_char(bytes[end - 1]) {
            end -= 1;
        }
        let cand = &before[end..];
        if !cand.is_empty() && (cand.as_bytes()[0].is_ascii_alphabetic() || cand.as_bytes()[0] == b'_') {
            names.push(cand.to_string());
        }
    }
    names
}

/// A string literal that is still open at the end of a line.
#[derive(Clone, Copy)]
enum OpenString {
    /// JS/TS template literal: `\` escapes and `${` opens code again.
    Template,
    /// Go raw string: nothing escapes.
    Backtick,
    /// Rust `"..."`, which may run over several lines.
    Quoted,
    /// Rust raw string with this many `#`.
    Raw(usize),
    /// C# `@"..."`, where `""` is a quote.
    Verbatim,
}

/// Index of the `/` that closes a JS regex literal opened at `start`, or `None` when the `/` there
/// is a division (or a JSX closing tag).
fn js_regex_end(bytes: &[u8], start: usize) -> Option<usize> {
    let before = bytes[..start].trim_ascii_end();
    let value_expected = match before.last() {
        None => true,
        Some(b'>') => before.ends_with(b"=>"),
        Some(c) => {
            b"(,=:[!&|?{};+-*%~^".contains(c)
                || before.ends_with(b"return")
                || before.ends_with(b"typeof")
                || before.ends_with(b"case")
        }
    };
    if !value_expected {
        return None;
    }
    let mut in_class = false;
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Last line (1-based) of the braced declaration that starts at `start_idx`.
///
/// Braces inside strings and comments do not count. A block inside parentheses (a destructured
/// parameter, a callback argument) is not the body of the declaration.
fn find_brace_span_end(ext: &str, lines: &[&str], start_idx: usize) -> usize {
    let js = matches!(ext, "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs");
    let rust = ext == "rs";
    let go = ext == "go";
    let csharp = ext == "cs";
    let mut depth: i32 = 0;
    let mut parens: i32 = 0;
    // A `{` outside all parentheses has opened: its matching `}` ends the declaration.
    let mut saw_body = false;
    // Only blocks inside parentheses so far, as in `const x = wrap(() => { ... })`.
    let mut saw_inner = false;
    let mut in_block_comment = false;
    let mut open: Option<OpenString> = None;
    // Brace depth at which each `${` of a template literal was opened.
    let mut substitutions: Vec<i32> = Vec::new();
    for (idx, raw) in lines.iter().enumerate().skip(start_idx) {
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if in_block_comment {
                if bytes[i..].starts_with(b"*/") {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(kind) = open {
                match (kind, bytes[i]) {
                    (OpenString::Template | OpenString::Quoted, b'\\') => i += 1,
                    (OpenString::Template | OpenString::Backtick, b'`') => open = None,
                    (OpenString::Template, b'$') if bytes.get(i + 1) == Some(&b'{') => {
                        substitutions.push(depth);
                        depth += 1;
                        open = None;
                        i += 1;
                    }
                    (OpenString::Quoted, b'"') => open = None,
                    (OpenString::Raw(hashes), b'"')
                        if bytes[i + 1..].iter().take_while(|&&c| c == b'#').count() >= hashes =>
                    {
                        open = None;
                        i += hashes;
                    }
                    (OpenString::Verbatim, b'"') => {
                        if bytes.get(i + 1) == Some(&b'"') {
                            i += 1;
                        } else {
                            open = None;
                        }
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            match bytes[i] {
                b'/' if bytes.get(i + 1) == Some(&b'/') => break,
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    in_block_comment = true;
                    i += 1;
                }
                b'/' if js => {
                    if let Some(end) = js_regex_end(bytes, i) {
                        i = end;
                    }
                }
                b'`' if js => open = Some(OpenString::Template),
                b'`' if go => open = Some(OpenString::Backtick),
                b'r' if rust
                    && (i == 0 || !is_ident_char(bytes[i - 1]) || bytes[i - 1] == b'b') =>
                {
                    let hashes = bytes[i + 1..].iter().take_while(|&&c| c == b'#').count();
                    if bytes.get(i + 1 + hashes) == Some(&b'"') {
                        open = Some(OpenString::Raw(hashes));
                        i += 1 + hashes;
                    }
                }
                b'@' if csharp && bytes.get(i + 1) == Some(&b'"') => {
                    open = Some(OpenString::Verbatim);
                    i += 1;
                }
                b'"' if rust => open = Some(OpenString::Quoted),
                quote @ (b'"' | b'\'') => {
                    // A `'` is a string only where it cannot be a Rust lifetime or an apostrophe.
                    let opens = quote == b'"'
                        || (bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\''))
                        || bytes.get(i + 2) == Some(&b'\'')
                        || (js && (i == 0 || !is_ident_char(bytes[i - 1])));
                    if opens {
                        let mut j = i + 1;
                        while j < bytes.len() && bytes[j] != quote {
                            j += if bytes[j] == b'\\' { 2 } else { 1 };
                        }
                        // An unclosed quote runs to the end of its line, except a lone
                        // JS apostrophe, which is text.
                        if j < bytes.len() || quote == b'"' {
                            i = j;
                        }
                    }
                }
                b'(' => parens += 1,
                b')' => {
                    parens -= 1;
                    if parens <= 0
                        && depth == 0
                        && saw_inner
                        && !saw_body
                        && bytes[i + 1..].trim_ascii().is_empty()
                        && !lines
                            .get(idx + 1)
                            .is_some_and(|next| next.trim_start().starts_with('{'))
                    {
                        return idx + 1;
                    }
                }
                b'{' => {
                    if parens <= 0 {
                        saw_body = true;
                    } else {
                        saw_inner = true;
                    }
                    depth += 1;
                }
                b'}' => {
                    if substitutions.last() == Some(&(depth - 1)) {
                        substitutions.pop();
                        depth -= 1;
                        open = Some(OpenString::Template);
                    } else if saw_body || saw_inner {
                        depth -= 1;
                        if depth <= 0 && saw_body && parens <= 0 {
                            return idx + 1;
                        }
                    }
                }
                b';' if depth == 0 && parens <= 0 => return idx + 1,
                _ => {}
            }
            i += 1;
        }
    }
    lines.len()
}

fn find_python_span_end(lines: &[&str], start_idx: usize) -> usize {
    let base_indent = lines[start_idx].len() - lines[start_idx].trim_start().len();
    let mut last_non_blank = start_idx;
    let mut in_triple: Option<&[u8; 3]> = None;
    let mut paren_depth: i32 = 0;

    let scan_line_state = |raw: &str, in_triple: &mut Option<&[u8; 3]>, paren_depth: &mut i32| {
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        let mut in_sq = false;
        let mut in_dq = false;
        while i < bytes.len() {
            if let Some(delim) = *in_triple {
                if bytes[i..].starts_with(delim) {
                    *in_triple = None;
                    i += 3;
                } else if bytes[i] == b'\\' {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_sq {
                if bytes[i] == b'\\' {
                    i += 2;
                } else {
                    if bytes[i] == b'\'' {
                        in_sq = false;
                    }
                    i += 1;
                }
                continue;
            }
            if in_dq {
                if bytes[i] == b'\\' {
                    i += 2;
                } else {
                    if bytes[i] == b'"' {
                        in_dq = false;
                    }
                    i += 1;
                }
                continue;
            }
            if bytes[i] == b'#' {
                break;
            }
            if bytes[i..].starts_with(b"\"\"\"") {
                *in_triple = Some(b"\"\"\"");
                i += 3;
                continue;
            }
            if bytes[i..].starts_with(b"'''") {
                *in_triple = Some(b"'''");
                i += 3;
                continue;
            }
            match bytes[i] {
                b'\'' => in_sq = true,
                b'"' => in_dq = true,
                b'(' | b'[' | b'{' => *paren_depth += 1,
                b')' | b']' | b'}' => *paren_depth = (*paren_depth - 1).max(0),
                _ => {}
            }
            i += 1;
        }
    };

    scan_line_state(lines[start_idx], &mut in_triple, &mut paren_depth);
    for (idx, raw) in lines.iter().enumerate().skip(start_idx + 1) {
        let trimmed = raw.trim();
        if in_triple.is_none() && paren_depth == 0 && !trimmed.is_empty() && !trimmed.starts_with('#')
        {
            let indent = raw.len() - raw.trim_start().len();
            if indent <= base_indent {
                break;
            }
        }
        if !trimmed.is_empty() {
            last_non_blank = idx;
        }
        scan_line_state(raw, &mut in_triple, &mut paren_depth);
    }
    last_non_blank + 1
}

fn find_markdown_span_end(lines: &[&str], start_idx: usize, start_level: usize) -> usize {
    let mut in_fence = false;
    let mut fence_ch = b'`';
    let mut last_non_blank = start_idx;
    for (idx, raw) in lines.iter().enumerate().skip(start_idx + 1) {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let b = trimmed.as_bytes()[0];
            if !in_fence {
                in_fence = true;
                fence_ch = b;
            } else if b == fence_ch {
                in_fence = false;
            }
        } else if !in_fence {
            if let Some((lvl, _)) = markdown_heading_info(raw) {
                if lvl <= start_level {
                    break;
                }
            }
        }
        if !raw.trim().is_empty() {
            last_non_blank = idx;
        }
    }
    last_non_blank + 1
}

fn find_symbol_spans(ext: &str, lines: &[&str], symbol: &str) -> Vec<(usize, usize)> {
    let mut exact = Vec::new();
    let mut fallback_ci = Vec::new();
    let sym_slug = slugify_heading(symbol);
    let mut in_md_fence = false;
    let mut md_fence_ch = b'`';
    let is_md = is_markdown_ext(ext);

    for (idx, raw) in lines.iter().enumerate() {
        let line = raw.trim_end_matches('\r');
        if is_md {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                let b = trimmed.as_bytes()[0];
                if !in_md_fence {
                    in_md_fence = true;
                    md_fence_ch = b;
                } else if b == md_fence_ch {
                    in_md_fence = false;
                }
                continue;
            }
            if in_md_fence {
                continue;
            }
            if let Some((lvl, title)) = markdown_heading_info(line) {
                if title == symbol {
                    exact.push((idx + 1, find_markdown_span_end(lines, idx, lvl)));
                } else if title.eq_ignore_ascii_case(symbol)
                    || (!sym_slug.is_empty() && slugify_heading(title) == sym_slug)
                {
                    fallback_ci.push((idx + 1, find_markdown_span_end(lines, idx, lvl)));
                }
            }
            continue;
        }

        if !is_outline_line(ext, line) {
            continue;
        }
        let names = extract_decl_names(ext, line);
        if names.iter().any(|n| n == symbol) {
            let end = if ext == "py" {
                find_python_span_end(lines, idx)
            } else {
                find_brace_span_end(ext, lines, idx)
            };
            exact.push((idx + 1, end));
        }
    }

    if !exact.is_empty() {
        exact
    } else {
        fallback_ci
    }
}

/// Words that look like a declared name in `name (...) {` but start a statement.
const STATEMENT_WORDS: &[&str] = &[
    "if", "else", "for", "foreach", "while", "do", "switch", "case", "catch", "return", "new",
    "await", "throw", "typeof", "sizeof", "nameof", "using", "lock", "yield", "delete", "function",
    "fixed", "when",
];

/// Name declared by a line inside a class or block: a method, a field holding a function, or a
/// C# property. Used only when no top-level declaration has the wanted name.
fn member_decl_name<'a>(ext: &str, lines: &[&'a str], idx: usize) -> Option<&'a str> {
    let line: &'a str = lines[idx].trim();
    if line.starts_with("//") || line.starts_with('*') || line.starts_with("/*") {
        return None;
    }
    let js = matches!(ext, "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs");
    let mut s = line;
    loop {
        let rest = [
            "export",
            "default",
            "public",
            "private",
            "protected",
            "internal",
            "static",
            "async",
            "readonly",
            "override",
            "abstract",
            "virtual",
            "sealed",
            "partial",
            "declare",
            "get",
            "set",
        ]
        .iter()
        .find_map(|word| {
            s.strip_prefix(word)
                .filter(|rest| rest.starts_with(char::is_whitespace))
        });
        match rest {
            Some(rest) => s = rest.trim_start(),
            None => break,
        }
    }
    if js {
        // `name = (a) => ...`, `name: async function () {`
        let field = s.strip_prefix('#').unwrap_or(s);
        if let Some(name) = take_leading_ident(field) {
            let rest = field[name.len()..].trim_start();
            let value = rest
                .strip_prefix('=')
                .filter(|v| !v.starts_with(['=', '>']))
                .or_else(|| rest.strip_prefix(':'));
            if let Some(value) = value {
                let value = value.trim_start();
                let value = value.strip_prefix("async ").unwrap_or(value).trim_start();
                let arrow = line.contains("=>")
                    && (value.starts_with(['(', '<'])
                        || take_leading_ident(value)
                            .is_some_and(|p| value[p.len()..].trim_start().starts_with("=>")));
                if arrow || value.starts_with("function") {
                    return Some(name);
                }
            }
        }
    }

    let paren = line.find('(');
    let next_line = || {
        lines[idx + 1..]
            .iter()
            .map(|l| l.trim())
            .find(|l| !l.is_empty())
            .unwrap_or_default()
    };
    // The identifier ending `head`, and the text before it.
    let split_name = |head: &'a str| -> Option<(&'a str, &'a str)> {
        let mut head = head.trim_end();
        if head.ends_with('>') {
            let mut depth = 0i32;
            for (i, b) in head.bytes().enumerate().rev() {
                depth += i32::from(b == b'>') - i32::from(b == b'<');
                if depth == 0 {
                    head = head[..i].trim_end();
                    break;
                }
            }
        }
        let start = head
            .bytes()
            .rposition(|b| !is_ident_char(b))
            .map_or(0, |i| i + 1);
        let (prefix, name) = head.split_at(start);
        let prefix = prefix.trim_end();
        let statement = prefix
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| STATEMENT_WORDS.contains(&word) && word != "new");
        let expression = prefix.contains(['=', '(', ')', '{', '"', '\'', ';'])
            || prefix.contains(" ? ")
            || prefix.ends_with('.')
            || prefix.ends_with("->")
            || prefix.ends_with("new")
            || prefix.ends_with('!');
        let valid = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && !STATEMENT_WORDS.contains(&name);
        (valid && !statement && !expression).then_some((prefix, name))
    };

    // C# property: `Type Name {`, `Type Name =>`, or `Type Name` with the brace on the next line.
    if ext == "cs" {
        let cut = [line.find('{'), line.find("=>")]
            .into_iter()
            .flatten()
            .min();
        let head = match cut {
            Some(cut) if paren.is_none_or(|p| cut < p) => Some(&line[..cut]),
            None if paren.is_none() && next_line().starts_with('{') => Some(line),
            _ => None,
        };
        if let Some((prefix, name)) = head.and_then(split_name) {
            let type_declaration = prefix.split_whitespace().any(|w| {
                matches!(
                    w,
                    "class" | "struct" | "interface" | "record" | "enum" | "namespace"
                )
            });
            if !prefix.is_empty() && !type_declaration {
                return Some(name);
            }
        }
    }

    let paren = paren?;
    let (prefix, name) = split_name(&line[..paren])?;
    // Find what follows the matching `)`: a body, a return type, or `;` for a prototype.
    let mut depth = 0i32;
    let mut tail = None;
    'scan: for (n, text) in std::iter::once(&line[paren..])
        .chain(lines[idx + 1..].iter().copied())
        .take(60)
        .enumerate()
    {
        let mut quote = 0u8;
        let mut escaped = false;
        for (i, b) in text.bytes().enumerate() {
            if quote != 0 {
                if !escaped && b == quote {
                    quote = 0;
                }
                escaped = !escaped && b == b'\\';
                continue;
            }
            match b {
                b'"' | b'\'' => quote = b,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        let rest = text[i + 1..].trim();
                        tail = Some(if rest.is_empty() {
                            lines[idx + n + 1..]
                                .iter()
                                .map(|l| l.trim())
                                .find(|l| !l.is_empty())
                                .unwrap_or_default()
                        } else {
                            rest
                        });
                        break 'scan;
                    }
                }
                _ => {}
            }
        }
    }
    let tail = tail?;
    let body = [
        "{", "=>", ":", "const", "noexcept", "override", "final", "where ", "throws ", "->",
    ]
    .iter()
    .any(|start| tail.starts_with(start));
    (body || (tail.starts_with(';') && !prefix.is_empty())).then_some(name)
}

/// Names declared on one line at any nesting depth.
fn nested_decl_names(ext: &str, lines: &[&str], idx: usize) -> Vec<String> {
    let line = lines[idx].trim();
    let c_like = matches!(ext, "c" | "cpp" | "cc" | "h" | "hpp");
    let mut names = Vec::new();
    // For C and C++ the outline rule takes any `(...) {`, `if` included: use the member rule.
    let listed = if c_like {
        ["class ", "struct ", "enum ", "namespace "]
            .iter()
            .any(|kw| line.starts_with(kw))
    } else {
        is_outline_line(ext, line)
    };
    if listed {
        names = extract_decl_names(ext, line);
    }
    if !matches!(ext, "rs" | "py" | "pyi" | "go" | "lua" | "luau") {
        if let Some(name) = member_decl_name(ext, lines, idx) {
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    names.retain(|n| !STATEMENT_WORDS.contains(&n.as_str()));
    names
}

fn code_span(ext: &str, lines: &[&str], idx: usize) -> (usize, usize) {
    let end = if matches!(ext, "py" | "pyi") {
        find_python_span_end(lines, idx)
    } else {
        find_brace_span_end(ext, lines, idx)
    };
    (idx + 1, end)
}

fn nested_spans(ext: &str, lines: &[&str], symbol: &str) -> Vec<(usize, usize)> {
    (0..lines.len())
        .filter(|&i| lines[i].contains(symbol))
        .filter(|&i| nested_decl_names(ext, lines, i).iter().any(|n| n == symbol))
        .map(|i| code_span(ext, lines, i))
        .collect()
}

/// Spans for `symbol`: a top-level declaration, else a nested one, else `Container.member` /
/// `Container::member`.
fn resolve_symbol_spans(ext: &str, lines: &[&str], symbol: &str) -> Vec<(usize, usize)> {
    let spans = find_symbol_spans(ext, lines, symbol);
    if !spans.is_empty() || is_markdown_ext(ext) {
        return spans;
    }
    let spans = nested_spans(ext, lines, symbol);
    if !spans.is_empty() {
        return spans;
    }
    let Some((container, member)) = symbol.rsplit_once("::").or_else(|| symbol.rsplit_once('.'))
    else {
        return spans;
    };
    let container = container.rsplit(['.', ':']).next().unwrap_or(container);
    let mut outer = find_symbol_spans(ext, lines, container);
    if outer.is_empty() {
        outer = nested_spans(ext, lines, container);
    }
    let out_of_line = format!("{container}::{member}(");
    let is_member = |i: usize| {
        let line = lines[i].trim();
        if line.contains(&out_of_line) && !line.ends_with(';') {
            return true;
        }
        if !nested_decl_names(ext, lines, i).iter().any(|n| n == member) {
            return false;
        }
        // Go declares methods outside the type, naming it in the receiver.
        let receiver = line
            .strip_prefix("func (")
            .and_then(|rest| rest.split_once(')'))
            .is_some_and(|(receiver, _)| {
                receiver
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|word| word == container)
            });
        receiver || outer.iter().any(|&(s, e)| i + 1 > s && i < e)
    };
    (0..lines.len())
        .filter(|&i| lines[i].contains(member) && is_member(i))
        .map(|i| code_span(ext, lines, i))
        .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let next = (diagonal + usize::from(ca != cb))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            diagonal = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// Error text for a symbol that was not found: the closest declared names with their line ranges,
/// so that the next call can name one of them.
fn missing_symbol_message(file: &str, ext: &str, lines: &[&str], symbol: &str) -> String {
    const SHOWN: usize = 8;
    let normalize = |s: &str| -> String {
        s.chars()
            .filter(|c| !matches!(c, '_' | '-' | ' '))
            .flat_map(char::to_lowercase)
            .take(64)
            .collect()
    };
    let wanted = normalize(
        symbol
            .rsplit_once("::")
            .or_else(|| symbol.rsplit_once('.'))
            .map_or(symbol, |(_, member)| member),
    );
    let markdown = is_markdown_ext(ext);
    let mut declared: Vec<(usize, String)> = Vec::new();
    for idx in 0..lines.len() {
        let names = if markdown {
            markdown_heading_info(lines[idx])
                .map(|(_, title)| vec![title.to_string()])
                .unwrap_or_default()
        } else {
            nested_decl_names(ext, lines, idx)
        };
        declared.extend(names.into_iter().map(|name| (idx, name)));
    }
    let mut near: Vec<(usize, usize)> = declared
        .iter()
        .enumerate()
        .filter_map(|(at, (_, name))| {
            let name = normalize(name);
            let distance = edit_distance(&wanted, &name);
            let shorter = wanted.chars().count().min(name.chars().count());
            let contained = shorter >= 3 && (name.contains(&wanted) || wanted.contains(&name));
            let score = if distance == 0 {
                0
            } else if contained || distance <= (wanted.chars().count() / 3).max(1) {
                1 + distance
            } else {
                return None;
            };
            Some((score, at))
        })
        .collect();
    near.sort_unstable();
    let (label, picked): (&str, Vec<usize>) = if near.is_empty() {
        ("declared here", (0..declared.len()).collect())
    } else {
        ("nearest", near.into_iter().map(|(_, at)| at).collect())
    };
    let mut message = format!("slice: symbol '{symbol}' not found in '{file}'");
    if picked.is_empty() {
        message.push_str("; no declarations recognised (try slice FILE:1-80 or rg -n)\n");
        return message;
    }
    let list: Vec<String> = picked
        .iter()
        .take(SHOWN)
        .map(|&at| {
            let (idx, name) = &declared[at];
            let (start, end) = if markdown {
                let level = markdown_heading_info(lines[*idx]).map_or(1, |(level, _)| level);
                (idx + 1, find_markdown_span_end(lines, *idx, level))
            } else {
                code_span(ext, lines, *idx)
            };
            format!("{name} L{start}-L{end}")
        })
        .collect();
    message.push_str(&format!("; {label}: {}", list.join(", ")));
    if picked.len() > SHOWN {
        message.push_str(&format!(
            " (+{} more: outline {file})",
            picked.len() - SHOWN
        ));
    }
    message.push('\n');
    message
}
