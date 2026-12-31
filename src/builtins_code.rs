use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::Ordering;

use deno_task_shell::{ExecuteResult, ShellCommand, ShellCommandContext};
use futures::future::LocalBoxFuture;
use futures::FutureExt;
use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;

use crate::args::{FlagSpec, ParseOptions, PosixArgParser};
use crate::shell::search::{FileTypes, WalkConfig, WorkspaceWalk};
use crate::shell::{arg_strings, canonicalize_clean, format_path_display, ExecCtx, PathAccess};
use crate::trigram_index::TrigramQuery;
use crate::workspace_cache;

const MAX_OUTLINE_FILE_BYTES: u64 = 2 * 1024 * 1024;

// The `jq` built-in lives in `jq/`; re-exported for the shell dispatch tables.
pub(crate) use crate::jq::{jq_unsupported_filter_reason, run_jq_sync, JqCommand, JQ_SPECS};

// ============================================================================
// Built-in: `outline` (multi-language structural code skeleton)
// ============================================================================

pub struct OutlineCommand {
    pub(crate) ctx: ExecCtx,
}

impl ShellCommand for OutlineCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                let (c, out, err) = run_outline_sync(&args, &cwd, &ctx);
                if !out.is_empty() {
                    let _ = stdout.write_all(out.as_bytes());
                }
                if !err.is_empty() {
                    let _ = stderr.write_all(err.as_bytes());
                }
                c
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

include!("shared/code.rs");

pub(crate) fn looks_like_code_symbol(line: &str) -> bool {
    // Keep Markdown `#` headings strictly out of `looks_like_code_symbol` (used by `digest.rs`).
    // This runs on lines of unknown origin (logs, prose, diffs), so a `def` line counts only
    // when a method name follows it: "def: see glossary" is not a symbol.
    is_outline_line("rs", line)
        || (is_outline_line("py", line) && !is_def_without_method_name(line))
        || is_outline_line("rb", line)
        || is_outline_line("ts", line)
        || is_outline_line("go", line)
        || is_outline_line("luau", line)
        || is_cs_declaration(line, false)
}

const OUTLINE_SPECS: &[FlagSpec] = &[
    FlagSpec::usize_range("max_lines", Some('n'), Some("max-lines"), 0, usize::MAX),
    FlagSpec::str("match", None, Some("match")),
    FlagSpec::flag("help", Some('h'), Some("help")),
];

pub(crate) fn run_outline_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
) -> (i32, String, String) {
    let parsed = match PosixArgParser::parse("outline", OUTLINE_SPECS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    if parsed.has("help") {
        return (
            0,
            PosixArgParser::format_usage(
                "outline",
                "[OPTIONS] [PATH...]",
                "Print structural code outlines for source files or directories. With --match REGEX, only matching declaration lines count toward --max-lines.",
                OUTLINE_SPECS,
            ),
            String::new(),
        );
    }
    let max_lines: usize = parsed.last_usize("max_lines").unwrap_or(200);
    let match_pattern = parsed.last_str("match").map(str::to_string);
    let matcher = match match_pattern.as_deref() {
        Some(pattern) => match RegexMatcherBuilder::new().build(pattern) {
            Ok(m) => Some(m),
            Err(e) => {
                return (
                    1,
                    String::new(),
                    format!("outline: invalid --match regex: {e}\n"),
                )
            }
        },
        None => None,
    };
    let match_trigram_query = match_pattern.as_deref().map(|pat| {
        TrigramQuery::from_patterns(&[pat.to_string()], false, Some(false), false, false, false)
    });
    let mut targets = parsed.into_positionals();
    if targets.is_empty() {
        targets.push(".".to_string());
    }

    let mut files: Vec<(std::path::PathBuf, bool, bool)> = Vec::new();
    let mut skipped_ignored = 0usize;
    let mut dir_walk_has_code_files = false;
    let mut pruned_walk_trees: Vec<std::sync::Arc<workspace_cache::TreeRecord>> = Vec::new();
    let cache = workspace_cache::global();

    for t in &targets {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return (124, String::new(), String::new());
        }
        if crate::shell::fence::is_null_device(t) {
            // `/dev/null` / `NUL`: an empty file has no declarations to outline.
            continue;
        }
        let full = match ctx.resolve_path(cwd, t, PathAccess::Read) {
            Ok(p) => p,
            Err(msg) => return (1, String::new(), format!("{msg}\n")),
        };
        if full.is_file() {
            files.push((full, false, true));
        } else if full.is_dir() {
            let walk_root = canonicalize_clean(&full).unwrap_or_else(|_| full.clone());
            let roots = [walk_root.clone()];
            let no_types = FileTypes::none();
            let walk_cfg = WalkConfig {
                roots: &roots,
                cwd,
                standard_filters: true,
                hidden: false,
                no_ignore: false,
                max_depth: None,
                globs: &[],
                types: &no_types,
                name_filter: None,
            };
            let active_tq = match_trigram_query.as_ref().filter(|q| !q.is_all());
            // Only use trigram-pruned directory walk when a warm in-memory `TreeRecord` already
            // exists so we always hold the complete directory inventory (even across evictions or
            // ephemeral CLI runs) for Markdown suppression & unsupported-extension diagnostics.
            let warm_tree = if !ctx.stats.ephemeral
                && cache.is_enabled()
                && active_tq.is_some()
                && crate::shell::search::cached_trees_match_outside_ignore_rules(&walk_root)
            {
                cache.get_tree(&walk_root, false, false, None)
            } else {
                None
            };
            if let Some(tree) = warm_tree {
                let collected = std::sync::Mutex::new(Vec::<(std::path::PathBuf, bool)>::new());
                let outcome = match WorkspaceWalk::visit_entries_parallel_indexed(
                    &walk_cfg,
                    ctx,
                    None,
                    true,
                    true,
                    false,
                    active_tq,
                    Vec::new,
                    |local, entry, _preloaded| {
                        local.push((entry.abs_path.to_path_buf(), entry.watched));
                    },
                    |mut local| {
                        if !local.is_empty() {
                            if let Ok(mut g) = collected.lock() {
                                g.append(&mut local);
                            }
                        }
                    },
                ) {
                    Ok(o) => o,
                    Err(msg) => return (1, String::new(), format!("outline: {msg}\n")),
                };
                if outcome.aborted {
                    return (124, String::new(), String::new());
                }
                skipped_ignored += outcome.skipped_ignored;
                for e in tree.entries.iter() {
                    if e.is_file
                        && has_outline_rules(&e.ext_lower)
                        && !is_markdown_ext(&e.ext_lower)
                    {
                        dir_walk_has_code_files = true;
                        break;
                    }
                }
                pruned_walk_trees.push(tree);
                for (abs_path, watched) in collected.into_inner().unwrap_or_default() {
                    files.push((abs_path, watched, false));
                }
            } else {
                let outcome = match WorkspaceWalk::collect_files(&walk_cfg, ctx, true, false) {
                    Ok(o) => o,
                    Err(msg) => return (1, String::new(), format!("outline: {msg}\n")),
                };
                if outcome.aborted {
                    return (124, String::new(), String::new());
                }
                skipped_ignored += outcome.skipped_ignored;
                for f in outcome.files {
                    files.push((f.abs_path, f.watched, false));
                }
            }
        } else {
            return (1, String::new(), format!("outline: {t}: not found\n"));
        }
    }
    if skipped_ignored > 0 {
        ctx.stats.meta.lock().hint = Some(format!("{skipped_ignored} hidden/ignored skipped"));
    }
    files.sort();

    // In directory walks containing source code, skip Markdown files so `CHANGELOG.md` /
    // `README.md` headings do not crowd out code declarations under `--max-lines`; still
    // outline Markdown when passed explicitly (`outline README.md`) or in docs-only dirs.
    let walk_has_code_files = dir_walk_has_code_files
        || files.iter().any(|(f, _, explicit)| {
            if *explicit {
                return false;
            }
            let ext = f
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            has_outline_rules(&ext) && !is_markdown_ext(&ext)
        });

    struct OutlineFileResult {
        idx: usize,
        explicit: bool,
        supported: bool,
        ext: String,
        disp: String,
        file_matched_outline: bool,
        matched_lines: Vec<String>,
        lossy_count: usize,
    }

    // Read and scan one file using the exact outline rules (size guard before reading,
    // binary NUL check, smart decode, Markdown fence tracking, and optional `--match`).
    let scan_one_file = |idx: usize,
                         file: &std::path::Path,
                         watched: bool,
                         explicit: bool,
                         per_file_cap: usize,
                         collect_lines: bool|
     -> Option<OutlineFileResult> {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return None;
        }
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !explicit && walk_has_code_files && is_markdown_ext(&ext) {
            return None;
        }
        let supported = has_outline_rules(&ext);
        let bytes = if let Some(b) = watched.then(|| cache.get_cached_bytes(file)).flatten() {
            if b.len() as u64 > MAX_OUTLINE_FILE_BYTES {
                return None;
            }
            b
        } else {
            if std::fs::metadata(file).is_ok_and(|m| m.len() > MAX_OUTLINE_FILE_BYTES) {
                return None;
            }
            let Ok(b) = (if watched {
                cache.read_file_for_watched_walk(file)
            } else {
                cache.read_file_verified(file)
            }) else {
                return None;
            };
            if b.len() as u64 > MAX_OUTLINE_FILE_BYTES {
                return None;
            }
            b
        };
        if memchr::memchr(0, &bytes[..bytes.len().min(8192)]).is_some() {
            return None;
        }
        let decoded = crate::encoding::decode_bytes_smart(&bytes, ctx.fallback_preference(), true);
        let text = decoded.text.strip_prefix('\u{feff}').unwrap_or(&decoded.text);
        let disp = format_path_display(cwd, file);
        let mut file_matched_outline = false;
        let mut matched_lines = Vec::new();
        let is_md = is_markdown_ext(&ext);
        // Shared CommonMark fence rules (indent <= 3 spaces, matching closer, and an
        // info string containing '`' is inline code rather than a fence opener).
        let mut md_fence = crate::digest::FenceTracker::default();
        for (line_idx, line) in text.lines().enumerate() {
            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                return None;
            }
            if is_md && md_fence.feed_line(line) {
                continue;
            }
            if is_outline_line(&ext, line) {
                file_matched_outline = true;
                if !collect_lines {
                    break;
                }
                let sig = line.trim_end().trim_end_matches('{').trim_end();
                if matcher
                    .as_ref()
                    .is_some_and(|m| !m.is_match(sig.as_bytes()).unwrap_or(false))
                {
                    continue;
                }
                matched_lines.push(format!("{disp}:{}: {sig}", line_idx + 1));
                if per_file_cap > 0 && matched_lines.len() >= per_file_cap {
                    break;
                }
            }
        }
        Some(OutlineFileResult {
            idx,
            explicit,
            supported,
            ext,
            disp,
            file_matched_outline,
            matched_lines,
            lossy_count: decoded.invalid_sequences,
        })
    };

    let mut out = String::new();
    let mut err = String::new();
    let mut emitted = 0usize;
    let mut truncated = false;
    let mut walk_outline_hit = false;
    let mut explicit_unsupported: Vec<String> = Vec::new();
    let mut walk_unsupported_exts: BTreeSet<String> = BTreeSet::new();

    // Process sorted files in bounded chunks so `--max-lines` bounds both work and retained memory.
    // Track remaining explicit targets in O(1) so once truncated + walk_outline_hit we skip all
    // remaining walked files without rescans or worker thread spawns.
    let mut remaining_explicit: usize = files.iter().filter(|(_, _, exp)| *exp).count();
    const OUTLINE_CHUNK_FILES: usize = 64;
    let mut chunk_start = 0usize;
    while chunk_start < files.len() {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return (124, out, String::new());
        }
        if truncated && walk_outline_hit {
            if remaining_explicit == 0 {
                break;
            }
            // Only visit remaining explicit targets (for unsupported-ext diagnostics), skipping walked files.
            for (idx, (file, watched, explicit)) in files[chunk_start..].iter().enumerate() {
                if !*explicit {
                    continue;
                }
                if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                    return (124, out, String::new());
                }
                let ext_check = file
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                if has_outline_rules(&ext_check) {
                    continue;
                }
                if let Some(r) = scan_one_file(chunk_start + idx, file, *watched, true, 0, false) {
                    ctx.record_lossy_replacements(r.lossy_count);
                    if !r.file_matched_outline {
                        let label = if r.ext.is_empty() {
                            format!("'{}'", r.disp)
                        } else {
                            format!(".{}", r.ext)
                        };
                        if !explicit_unsupported.contains(&label) {
                            explicit_unsupported.push(label);
                        }
                    }
                }
            }
            break;
        }
        let remaining_cap = if max_lines == 0 {
            0
        } else {
            max_lines.saturating_sub(emitted)
        };
        let chunk_len = if max_lines > 0 && !truncated {
            OUTLINE_CHUNK_FILES.min(remaining_cap.max(8))
        } else {
            OUTLINE_CHUNK_FILES
        };
        let chunk_end = (chunk_start + chunk_len).min(files.len());
        let slice_files = &files[chunk_start..chunk_end];
        remaining_explicit = remaining_explicit.saturating_sub(
            slice_files.iter().filter(|(_, _, exp)| *exp).count(),
        );
        let collect_lines = !truncated;
        let mut chunk_results: Vec<OutlineFileResult> = if slice_files.len() > 8 {
            let workers = std::thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(4)
                .min(slice_files.len().div_ceil(4))
                .clamp(1, 16);
            let next_idx = std::sync::atomic::AtomicUsize::new(0);
            let shared = std::sync::Mutex::new(Vec::<OutlineFileResult>::new());
            let scan_ref = &scan_one_file;
            std::thread::scope(|s| {
                for _ in 0..workers {
                    let next_ref = &next_idx;
                    let shared_ref = &shared;
                    s.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            let start = next_ref.fetch_add(4, Ordering::Relaxed);
                            if start >= slice_files.len() {
                                break;
                            }
                            let end = (start + 4).min(slice_files.len());
                            for (offset, (file, watched, explicit)) in
                                slice_files[start..end].iter().enumerate()
                            {
                                if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                                    break;
                                }
                                let ext_check = file
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .map(|e| e.to_ascii_lowercase())
                                    .unwrap_or_default();
                                let sup = has_outline_rules(&ext_check);
                                if truncated && ((*explicit && sup) || (!*explicit && walk_outline_hit)) {
                                    continue;
                                }
                                if let Some(res) = scan_ref(
                                    chunk_start + start + offset,
                                    file,
                                    *watched,
                                    *explicit,
                                    remaining_cap,
                                    collect_lines,
                                ) {
                                    local.push(res);
                                }
                            }
                            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                        if !local.is_empty() {
                            if let Ok(mut g) = shared_ref.lock() {
                                g.append(&mut local);
                            }
                        }
                    });
                }
            });
            let mut res = shared.into_inner().unwrap_or_default();
            res.sort_unstable_by_key(|r| r.idx);
            res
        } else {
            slice_files
                .iter()
                .enumerate()
                .filter_map(|(i, (file, watched, explicit))| {
                    let ext_check = file
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase())
                        .unwrap_or_default();
                    let sup = has_outline_rules(&ext_check);
                    if truncated && ((*explicit && sup) || (!*explicit && walk_outline_hit)) {
                        return None;
                    }
                    scan_one_file(
                        chunk_start + i,
                        file,
                        *watched,
                        *explicit,
                        remaining_cap,
                        collect_lines,
                    )
                })
                .collect()
        };

        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return (124, out, String::new());
        }

        for r in chunk_results.drain(..) {
            if truncated && ((r.explicit && r.supported) || (!r.explicit && walk_outline_hit)) {
                continue;
            }
            ctx.record_lossy_replacements(r.lossy_count);
            if r.file_matched_outline {
                if !r.explicit {
                    walk_outline_hit = true;
                }
                if !truncated {
                    for line in r.matched_lines {
                        let _ = writeln!(out, "{line}");
                        emitted += 1;
                        if max_lines > 0 && emitted >= max_lines {
                            truncated = true;
                            break;
                        }
                    }
                }
            }
            if !r.file_matched_outline && !r.supported {
                if r.explicit {
                    let label = if r.ext.is_empty() {
                        format!("'{}'", r.disp)
                    } else {
                        format!(".{}", r.ext)
                    };
                    if !explicit_unsupported.contains(&label) {
                        explicit_unsupported.push(label);
                    }
                } else if !r.ext.is_empty() {
                    walk_unsupported_exts.insert(format!(".{}", r.ext));
                }
            }
        }
        chunk_start = chunk_end;
    }

    // If `--match` pruned directory walks and no visited file matched any outline rule yet,
    // probe pruned files using the exact same `scan_one_file` logic (size cap, binary filter,
    // Markdown fence handling, generic declarations) so diagnostics match serial `outline` 100%.
    if !walk_outline_hit && !pruned_walk_trees.is_empty() {
        let mut unsupported_candidates: Vec<std::path::PathBuf> = Vec::new();
        'probe_supported: for tree in &pruned_walk_trees {
            for e in tree.entries.iter() {
                if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                    return (124, out, String::new());
                }
                if !e.is_file {
                    continue;
                }
                if walk_has_code_files && is_markdown_ext(&e.ext_lower) {
                    continue;
                }
                if has_outline_rules(&e.ext_lower) {
                    if let Some(res) = scan_one_file(0, &e.abs_path, true, false, 0, false) {
                        if res.file_matched_outline {
                            walk_outline_hit = true;
                            break 'probe_supported;
                        }
                    }
                } else {
                    // Include extensionless files too: generic declarations (e.g. `fn foo() {}`)
                    // in extensionless files set `walk_outline_hit` in serial `outline`.
                    unsupported_candidates.push(e.abs_path.clone());
                }
            }
        }
        if !walk_outline_hit {
            for p in unsupported_candidates {
                if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                    return (124, out, String::new());
                }
                if let Some(res) = scan_one_file(0, &p, true, false, 0, false) {
                    if res.file_matched_outline {
                        walk_outline_hit = true;
                        walk_unsupported_exts.clear();
                        break;
                    }
                    if !res.ext.is_empty() {
                        walk_unsupported_exts.insert(format!(".{}", res.ext));
                    }
                }
            }
        }
    }
    if truncated {
        let _ = writeln!(out, "... [truncated at {max_lines} outline lines — pass --max-lines 0 for all]");
    }
    for label in &explicit_unsupported {
        let _ = writeln!(err, "outline: no outline rules for {label}");
        walk_unsupported_exts.remove(label);
    }
    if !walk_outline_hit && !walk_unsupported_exts.is_empty() {
        let total = walk_unsupported_exts.len();
        let mut shown: Vec<&str> = walk_unsupported_exts
            .iter()
            .take(8)
            .map(String::as_str)
            .collect();
        if total > 8 {
            shown.push("...");
        }
        let _ = writeln!(err, "outline: no outline rules for {}", shown.join(", "));
    }
    (0, out, err)
}

// ============================================================================
// Built-in: `slice` (multi-file ranged line viewer in 1 call)
// ============================================================================

pub struct SliceCommand {
    pub(crate) ctx: ExecCtx,
}

impl ShellCommand for SliceCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                let (c, out, err) = run_slice_sync(&args, &cwd, &ctx);
                if !out.is_empty() {
                    let _ = stdout.write_all(out.as_bytes());
                }
                if !err.is_empty() {
                    let _ = stderr.write_all(err.as_bytes());
                }
                c
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}


const SLICE_SPECS: &[FlagSpec] = &[
    FlagSpec::usize_range("context", Some('C'), Some("context"), 0, usize::MAX),
    FlagSpec::flag("no_line_number", Some('N'), Some("no-line-number")),
    FlagSpec::flag("help", Some('h'), Some("help")),
];

pub(crate) fn run_slice_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
) -> (i32, String, String) {
    let parsed = match PosixArgParser::parse("slice", SLICE_SPECS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    if parsed.has("help") {
        return (
            0,
            PosixArgParser::format_usage(
                "slice",
                "[OPTIONS] <file:start-end[,start-end...] | file:line | file#symbol> [...]",
                "View line ranges (several comma-separated ranges per file) or symbol bodies from one or more files.",
                SLICE_SPECS,
            ),
            String::new(),
        );
    }
    let context = parsed.last_usize("context").unwrap_or(10);
    let show_nums = !parsed.has("no_line_number");
    let specs = parsed.into_positionals();

    if specs.is_empty() {
        return (
            1,
            String::new(),
            "slice: usage: slice <file:start-end[,start-end...] | file:line | file#symbol> [...]\n"
                .to_string(),
        );
    }

    let mut out = String::new();
    let mut err = String::new();
    let mut code = 0;
    // Sections printed so far: a blank line goes between sections, never before the first.
    let mut sections = 0usize;
    for raw in &specs {
        let Some(target) = parse_slice_target(raw, context) else {
            err.push_str(&format!(
                "slice: invalid spec '{raw}' (expected file:start-end, file:start-end,start-end, file:line, or file#symbol)\n"
            ));
            code = 1;
            continue;
        };
        let file_str = match target {
            SliceTarget::LineRanges(f, _) | SliceTarget::Symbol(f, _) => f,
        };
        let read = if crate::shell::fence::is_null_device(file_str) {
            // `/dev/null` / `NUL`: an empty file (reported as past EOF), never a path lookup.
            Ok(std::sync::Arc::new(Vec::new()))
        } else {
            let full = match ctx.resolve_path(cwd, file_str, PathAccess::Read) {
                Ok(p) => p,
                Err(msg) => {
                    err.push_str(&format!("{msg}\n"));
                    code = 1;
                    continue;
                }
            };
            workspace_cache::global().read_file_verified(&full)
        };
        match read {
            Ok(bytes) => {
                let decoded =
                    crate::encoding::decode_bytes_smart(&bytes, ctx.fallback_preference(), true);
                ctx.record_lossy_replacements(decoded.invalid_sequences);
                let text = decoded.text;
                let lines: Vec<&str> = text.lines().collect();
                match target {
                    SliceTarget::LineRanges(_, ranges) => {
                        // The file is read and decoded once; every range is its own headed section,
                        // in the order given.
                        for (start_l, end_l) in ranges {
                            if sections > 0 {
                                out.push('\n');
                            }
                            sections += 1;
                            if lines.is_empty() || start_l > lines.len() {
                                out.push_str(&format!(
                                    "==> {file_str}:{start_l}-{end_l} (of {}, past EOF) <==\n",
                                    lines.len()
                                ));
                                continue;
                            }
                            let s = start_l;
                            let e = end_l.min(lines.len());
                            out.push_str(&format!(
                                "==> {file_str}:{s}-{e} (of {}) <==\n",
                                lines.len()
                            ));
                            for lnum in s..=e {
                                let line = lines[lnum - 1].trim_end_matches('\r');
                                if show_nums {
                                    out.push_str(&format!("{lnum}: {line}\n"));
                                } else {
                                    out.push_str(&format!("{line}\n"));
                                }
                            }
                        }
                    }
                    SliceTarget::Symbol(_, symbol) => {
                        let ext = Path::new(file_str)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .unwrap_or_default();
                        let spans = resolve_symbol_spans(&ext, &lines, symbol);
                        if spans.is_empty() {
                            err.push_str(&missing_symbol_message(file_str, &ext, &lines, symbol));
                            code = 1;
                            continue;
                        }
                        if spans.len() > 1 {
                            let ranges: Vec<String> = spans
                                .iter()
                                .map(|(s, e)| format!("L{s}-L{}", e.min(&lines.len())))
                                .collect();
                            err.push_str(&format!(
                                "slice: '{symbol}' is declared {} times in '{file_str}': {}\n",
                                spans.len(),
                                ranges.join(", ")
                            ));
                        }
                        for (s, e) in spans {
                            if sections > 0 {
                                out.push('\n');
                            }
                            sections += 1;
                            let e_clamped = e.min(lines.len());
                            out.push_str(&format!(
                                "==> {file_str}:L{s}-L{e_clamped} ({symbol}) <==\n"
                            ));
                            for lnum in s..=e_clamped {
                                let line = lines[lnum - 1].trim_end_matches('\r');
                                if show_nums {
                                    out.push_str(&format!("{lnum}: {line}\n"));
                                } else {
                                    out.push_str(&format!("{line}\n"));
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                err.push_str(&format!("slice: {file_str}: {e}\n"));
                code = 1;
            }
        }
    }
    (code, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use crate::jq::testing::{check, eval, ErrorKind, ParseError};
    use serde_json::Value;

    struct Filter(String);

    fn parse_jq_expr(filter: &str) -> Result<Filter, ParseError> {
        check(filter, &[]).map(|()| Filter(filter.to_string()))
    }

    fn eval_jq(filter: &Filter, input: &Value, abort: &AtomicBool) -> Result<Vec<Value>, String> {
        eval(&filter.0, input, &[], abort)
    }

    #[test]
    fn jq_precedence_unary_recursion_and_values() {
        let doc: Value = serde_json::json!({"a": 5, "arr": [1, null, "x"]});

        let no_abort = AtomicBool::new(false);
        let mul_mod = parse_jq_expr("10 * 2 % 6").unwrap();
        assert_eq!(eval_jq(&mul_mod, &doc, &no_abort).unwrap(), vec![serde_json::json!(2)]);

        let sub_add = parse_jq_expr("10 - 3 + 2").unwrap();
        assert_eq!(eval_jq(&sub_add, &doc, &no_abort).unwrap(), vec![serde_json::json!(9)]);

        let neg_field = parse_jq_expr("-.a").unwrap();
        assert_eq!(eval_jq(&neg_field, &doc, &no_abort).unwrap(), vec![serde_json::json!(-5)]);

        let sci = parse_jq_expr("1e-5").unwrap();
        let sci_res = eval_jq(&sci, &doc, &no_abort).unwrap();
        assert!((sci_res[0].as_f64().unwrap() - 1e-5).abs() < 1e-12);

        let vals = parse_jq_expr(".arr[] | values").unwrap();
        assert_eq!(
            eval_jq(&vals, &doc, &no_abort).unwrap(),
            vec![serde_json::json!(1), serde_json::json!("x")]
        );

        let deep = format!("{}.{}", "(".repeat(200), ")".repeat(200));
        assert!(parse_jq_expr(&deep).is_err());

        // UTF-8 BOM + jq filter
        let bom_raw = "\u{FEFF}{\"k\":\"ok\"}";
        let clean_raw = bom_raw.strip_prefix('\u{FEFF}').unwrap_or(bom_raw);
        let parsed_doc: Value = serde_json::from_str(clean_raw).unwrap();
        let k_expr = parse_jq_expr(".k").unwrap();
        assert_eq!(
            eval_jq(&k_expr, &parsed_doc, &no_abort).unwrap(),
            vec![serde_json::json!("ok")]
        );
    }

    fn test_ctx() -> ExecCtx {
        ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
        }
    }

    /// Runs the built-in jq directly (no host-`jq` fallback) with an empty stdin.
    fn run_jq_direct(args: &[&str], cwd: &Path) -> (i32, String, String) {
        let ctx = test_ctx();
        let (stdin_r, stdin_w) = deno_task_shell::pipe();
        drop(stdin_w);
        let (out_r, mut out_w) = deno_task_shell::pipe();
        let (err_r, mut err_w) = deno_task_shell::pipe();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let code = run_jq_sync(&args, cwd, &ctx, stdin_r, &mut out_w, &mut err_w);
        drop(out_w);
        drop(err_w);
        let mut out = Vec::new();
        let mut err = Vec::new();
        out_r.pipe_to(&mut out).unwrap();
        err_r.pipe_to(&mut err).unwrap();
        (
            code,
            String::from_utf8_lossy(&out).replace("\r\n", "\n"),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    #[test]
    fn jq_string_interpolation_renders_parts_and_dynamic_keys() {
        let no_abort = AtomicBool::new(false);
        let ev = |filter: &str, doc: &Value| {
            eval_jq(&parse_jq_expr(filter).unwrap(), doc, &no_abort).unwrap()
        };
        let doc: Value = serde_json::json!({
            "a": 5, "b": "x", "id": 7, "v": "ok", "x": {"y": 9},
            "obj": {"k_7": 1}, "k_7": "dyn", "arr": [1, 2], "n": null, "o": {"q": true}
        });

        // Every JSON type renders like `tostring` (strings unquoted, the rest as JSON).
        assert_eq!(ev(r#""v=\(.a)""#, &doc), vec![serde_json::json!("v=5")]);
        assert_eq!(
            ev(r#""\(.a):\(.b)|\(.arr)|\(.n)|\(.o)""#, &doc),
            vec![serde_json::json!("5:x|[1,2]|null|{\"q\":true}")]
        );
        // Escapes decode around interpolations; `\\(` is a literal backslash + paren.
        assert_eq!(
            ev(r#""l\n\(.a)\t\"q\"\\""#, &doc),
            vec![serde_json::json!("l\n5\t\"q\"\\")]
        );
        assert_eq!(ev(r#""\\(.a)""#, &doc), vec![serde_json::json!(r"\(.a)")]);
        // Nested parens, a ')' inside an inner string, a comment, nested interpolation.
        assert_eq!(ev(r#""\((.a + 1) * 2)""#, &doc), vec![serde_json::json!("12")]);
        assert_eq!(ev(r#""\(.a | "x)y")""#, &doc), vec![serde_json::json!("x)y")]);
        assert_eq!(ev("\"\\(.a # )\n)\"", &doc), vec![serde_json::json!("5")]);
        assert_eq!(
            ev(r#""o=\(.x | "i=\(.y)")""#, &doc),
            vec![serde_json::json!("o=i=9")]
        );
        // Multiple outputs form a cartesian product; `empty` yields nothing.
        let mut prod: Vec<String> = ev(r#""\(1,2)-\(3,4)""#, &Value::Null)
            .into_iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        prod.sort();
        assert_eq!(prod, ["1-3", "1-4", "2-3", "2-4"]);
        assert!(ev(r#""\(empty)""#, &doc).is_empty());
        // Dynamic object keys and dynamic field access (also as a postfix stage).
        assert_eq!(ev(r#"{"k_\(.id)": .v}"#, &doc), vec![serde_json::json!({"k_7": "ok"})]);
        assert_eq!(ev(r#"."k_\(.id)""#, &doc), vec![serde_json::json!("dyn")]);
        assert_eq!(ev(r#".obj."k_\(.id)""#, &doc), vec![serde_json::json!(1)]);
        assert_eq!(ev(r#".obj."nope_\(.id)"?"#, &doc), vec![serde_json::json!(null)]);

        // `$vars` resolve inside interpolations (validated and evaluated).
        let vars = [("x", Value::String("hi".to_string()))];
        assert_eq!(
            eval(r#""\($x)\t\(.id)""#, &doc, &vars, &no_abort).unwrap(),
            vec![serde_json::json!("hi\t7")]
        );
        let undefined = check(r#""\($nope)""#, &["x"]);
        assert!(matches!(
            undefined.as_ref().map_err(|e| &*e.0),
            Err(ErrorKind::Syntax(m)) if m.contains("$nope is not defined")
        ));
    }

    #[test]
    fn jq_parse_errors_split_unsupported_features_from_syntax_typos() {
        let reason = |args: &[&str]| {
            jq_unsupported_filter_reason(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        let compile = |f: &str| check(f, &["ARGS"]);

        // Real jq features outside the built-in: `Unsupported`, fallback-eligible.
        for f in [
            r#"import "a" as a; 1"#,
            r#"include "a"; 1"#,
            "modulemeta",
            "builtins",
            "$__prog_args",
            "lenght",
            "@tsv2",
            "strflocaltime(\"%F\")",
            r#""\(.a | lenght)""#,
        ] {
            let r = reason(&[f]);
            assert!(
                r.as_deref().is_some_and(|s| s.starts_with("unsupported jq filter (")),
                "filter `{f}` -> {r:?}"
            );
            match compile(f) {
                Err(e) if matches!(*e.0, ErrorKind::Unsupported(_)) => assert!(
                    e.to_string().starts_with("jq: unsupported in built-in jq: "),
                    "{e}"
                ),
                other => panic!("filter `{f}`: expected Unsupported, got {other:?}"),
            }
        }

        // Formerly unsupported; now part of the built-in.
        for f in [
            ". as $v | $v",
            "reduce .[] as $x (0; . + $x)",
            "foreach .[] as $x (0; .)",
            "try .a catch .b",
            "def f: .; f",
            "label $out | 1",
            ".[] | @csv",
            "@base64",
            ".a |= 1",
            ".a += 1",
            ".a -= 1",
            ".a *= 2",
            ".a /= 2",
            ".a %= 2",
            ".a //= 3",
            ".a = 1",
            "..",
            ".. | numbers",
            "keys?",
            "(.a | tonumber)?",
            "$ENV.PATH",
            "$__loc__",
            "env",
            r#"sub("a"; "b")"#,
            r#"test("a"; "i")"#,
            "unique_by(.a)",
            r#""\(.a | @csv)""#,
            r#""\(. as $x | $x)""#,
        ] {
            assert_eq!(reason(&[f]), None, "filter `{f}`");
            assert!(compile(f).is_ok(), "filter `{f}`: {:?}", compile(f));
        }

        // Genuine typos stay fail-closed `Syntax` errors and never fall back.
        for f in [
            ".a +",
            ".[",
            "[1, 2",
            "{a: 1",
            "\"unterminated",
            "select()",
            ".a ]",
            "1 +* 2",
            "!true",
            "if . then 1",
            ". then",
            "$",
            r#""\(.a""#,
            r#""\()""#,
            r#""\(.a +)""#,
        ] {
            assert_eq!(reason(&[f]), None, "filter `{f}` must not fall back");
            assert!(
                matches!(
                    compile(f).as_ref().map_err(|e| &*e.0),
                    Err(ErrorKind::Syntax(_))
                ),
                "filter `{f}`"
            );
        }

        // Depth limits (here: nested interpolations) are `Syntax`, never fallback.
        let mut nested = ".a".to_string();
        for _ in 0..80 {
            nested = format!("\"\\({nested})\"");
        }
        assert_eq!(reason(&[nested.as_str()]), None);
        assert!(matches!(
            check(&nested, &[]).as_ref().map_err(|e| &*e.0),
            Err(ErrorKind::Syntax(m)) if m.contains("maximum depth")
        ));

        // Supported filters, field lookalikes of keywords, and `--arg`-bound `$ENV`.
        let supported: &[&[&str]] = &[
            &[".a == 1"],
            &[".try"],
            &[".a.reduce"],
            &["{reduce: 1}"],
            &["{try}"],
            &[".a | tostring | ltrimstr(\"x\")"],
            &[r#""\(.a)""#],
            &[".a? // 1"],
            &[".[]?"],
            &["--help"],
            &["--arg", "ENV", "x", "$ENV"],
        ];
        for args in supported {
            assert_eq!(reason(args), None, "args {args:?}");
        }
    }

    #[test]
    fn jq_del_removes_literal_and_computed_paths() {
        let doc: Value = serde_json::json!({"a": [{"k": 1, "v": 2}, 3], "b": 4, "n": null});
        let no_abort = AtomicBool::new(false);
        let eval = |f: &str| eval_jq(&parse_jq_expr(f).unwrap(), &doc, &no_abort);

        assert_eq!(
            eval("del(.a)").unwrap(),
            vec![serde_json::json!({"b": 4, "n": null})]
        );
        assert_eq!(
            eval(r#"del(.["b"]) | keys"#).unwrap(),
            vec![serde_json::json!(["a", "n"])]
        );
        assert_eq!(
            eval(r#"del(.a[0]["k"]) | .a[0]"#).unwrap(),
            vec![serde_json::json!({"v": 2})]
        );
        assert_eq!(
            eval("del(.a[0].v) | .a[0]").unwrap(),
            vec![serde_json::json!({"k": 1})]
        );
        assert_eq!(
            eval("del(.a | .[0]) | .a").unwrap(),
            vec![serde_json::json!([3])]
        );
        assert_eq!(
            eval("del(.a[1]) | .a | length").unwrap(),
            vec![serde_json::json!(1)]
        );
        // Negative indices count from the end.
        assert_eq!(
            eval(".a | del(.[-1])").unwrap(),
            vec![serde_json::json!([{"k": 1, "v": 2}])]
        );
        assert_eq!(
            eval(".a | del(.[-2])").unwrap(),
            vec![serde_json::json!([3])]
        );
        // A path that leads nowhere deletes nothing: missing key, null on the way, an index
        // past the end, and (jq 1.7) a negative index further back than the array is long.
        for noop in [
            "del(.missing)",
            "del(.missing.x)",
            "del(.n.x)",
            "del(.n[0])",
            "del(.a[9])",
            "del(.a[-3])",
            "del(.a[-9223372036854775808])",
            "del(.a[5].k)",
        ] {
            assert_eq!(eval(noop).unwrap(), vec![doc.clone()], "{noop}");
        }
        assert_eq!(
            eval_jq(&parse_jq_expr("del(.a)").unwrap(), &Value::Null, &no_abort).unwrap(),
            vec![Value::Null]
        );
        // A path through a value of the wrong type is an error, not a silent no-op.
        for bad in [
            "del(.b.x)",
            "del(.b[0])",
            "del(.a.k)",
            "del(.[0])",
            "del(.a[0][0])",
        ] {
            assert!(eval(bad).is_err(), "{bad}");
        }

        // Deleting from an indexed (16+ key) object keeps lookups and key order right.
        let wide = Value::Object((0..40).map(|i| (format!("k{i:02}"), Value::from(i))).collect());
        let out = eval_jq(
            &parse_jq_expr("del(.k03) | [.k02, .k03, .k04, .k39, length]").unwrap(),
            &wide,
            &no_abort,
        );
        assert_eq!(out.unwrap(), vec![serde_json::json!([2, null, 4, 39, 39])]);
        let keys = eval_jq(
            &parse_jq_expr("del(.k00) | keys_unsorted | .[0:2]").unwrap(),
            &wide,
            &no_abort,
        );
        assert_eq!(keys.unwrap(), vec![serde_json::json!(["k01", "k02"])]);

        // Computed paths, as `delpaths([path(f)])`.
        for (f, expected) in [
            ("del(.a[])", serde_json::json!({"a": [], "b": 4, "n": null})),
            ("del(.a, .b)", serde_json::json!({"n": null})),
            ("del(.a[.b])", doc.clone()),
            ("del(.a[0:1])", serde_json::json!({"a": [3], "b": 4, "n": null})),
            ("del(.a?)", serde_json::json!({"b": 4, "n": null})),
            ("del(.)", serde_json::json!(null)),
            ("del(.a[1.5])", serde_json::json!({"a": [{"k": 1, "v": 2}], "b": 4, "n": null})),
            (".a | del(.[] | select(. == 3))", serde_json::json!([{"k": 1, "v": 2}])),
            ("del(.a[0], .a[1])", serde_json::json!({"a": [], "b": 4, "n": null})),
        ] {
            assert_eq!(eval(f).unwrap(), vec![expected], "{f}");
        }
        assert!(eval("del(del(.a))").is_err());
        // Plain typos stay syntax errors.
        assert!(jq_unsupported_filter_reason(&["del".into()]).is_none());
        assert!(parse_jq_expr("del").is_err());
        assert!(parse_jq_expr("del(.a").is_err());
    }

    #[test]
    fn jq_raw_output0_refuses_a_string_holding_nul() {
        let (code, out, err) = run_jq_direct(
            &["-n", "--raw-output0", r#""x", "a\u0000b", "y""#],
            Path::new("."),
        );
        assert_eq!((code, out.as_str()), (5, "x\0"), "{err}");
        assert!(err.contains("Cannot dump a string containing NUL"), "{err}");
    }

    #[test]
    fn jq_string_conversions_never_truncate_deep_values() {
        for conversion in ["tojson", "tostring", "@json", "@text", r#""\(.)""#] {
            let filter = format!("reduce range(3000) as $i ([]; [.]) | {conversion}");
            let (code, out, err) = run_jq_direct(&["-n", filter.as_str()], Path::new("."));
            assert_eq!((code, out.as_str()), (5, ""), "{conversion}: {err}");
            assert!(err.contains("too deeply nested"), "{conversion}: {err}");
        }
        let (code, out, err) = run_jq_direct(
            &["-n", "reduce range(100) as $i ([]; [.]) | tojson | length"],
            Path::new("."),
        );
        assert_eq!((code, out.as_str()), (0, "202\n"), "{err}");
    }

    #[test]
    fn jq_long_decimal_literals_that_share_a_double_stay_distinct() {
        let filter = r#""[9007199254740993.0,9007199254740992.0,-9007199254740993.0,-9007199254740992.0]"
            | fromjson | sort, (unique | length), .[0] == .[1]"#;
        let (code, out, err) = run_jq_direct(&["-n", "-c", filter], Path::new("."));
        assert_eq!(
            (code, out.as_str()),
            (
                0,
                "[-9007199254740993.0,-9007199254740992.0,9007199254740992.0,9007199254740993.0]\n4\nfalse\n"
            ),
            "{err}"
        );
        let (_, out, _) = run_jq_direct(&["-n", "-c", "[100.0 == 1E+2, 1.50 == 1.5]"], Path::new("."));
        assert_eq!(out, "[true,true]\n");
    }

    #[test]
    fn jq_extended_regex_flag_ignores_pattern_whitespace() {
        let filter = r#"test("a b"; "x"), test("a b"), ("ab" | sub("a  b"; "c"; "x"))"#;
        let (code, out, err) = run_jq_direct(
            &["-n", "-r", &format!(r#""ab" | {filter}"#)],
            Path::new("."),
        );
        assert_eq!((code, out.as_str()), (0, "true\nfalse\nc\n"), "{err}");
    }

    #[test]
    fn jq_tsv_escapes_fields_and_other_formats() {
        let filter = r#"["é\t\n\r\\", null, 42, true, "", 1.5] | @tsv"#;
        let (code, out, err) = run_jq_direct(&["-n", "-r", filter], Path::new("."));
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "é\\t\\n\\r\\\\\t\t42\ttrue\t\t1.5\n");

        let (code, out, err) = run_jq_direct(
            &["-n", "-r", r#"[[1, "a"], [2, "b"]] | .[] | @tsv"#],
            Path::new("."),
        );
        assert_eq!((code, out.as_str()), (0, "1\ta\n2\tb\n"), "{err}");
        let (code, out, err) = run_jq_direct(
            &["-n", "-c", r#"[] | @tsv, ([null] | @tsv)"#],
            Path::new("."),
        );
        assert_eq!((code, out.as_str()), (0, "\"\"\n\"\"\n"), "{err}");
        let (code, out, err) =
            run_jq_direct(&["-n", "-r", r#""row: \([1, 2] | @tsv)""#], Path::new("."));
        assert_eq!((code, out.as_str()), (0, "row: 1\t2\n"), "{err}");

        for bad in ["1 | @tsv", "null | @tsv", "[{}] | @tsv", "[[]] | @tsv"] {
            let (code, _, err) = run_jq_direct(&["-n", bad], Path::new("."));
            assert_ne!(code, 0, "{bad}");
            assert!(err.contains("tsv"), "{bad}: {err}");
        }
        for (filter, expected) in [
            (r#"[1,"a\"b",null] | @csv"#, "1,\"a\"\"b\",\n"),
            (r#""t" | @tsv "v=\(["a","b"])""#, "v=a\tb\n"),
            (r#"{a:1} | @json"#, "{\"a\":1}\n"),
        ] {
            let (code, out, err) = run_jq_direct(&["-n", "-r", filter], Path::new("."));
            assert_eq!((code, out.as_str()), (0, expected), "{filter}: {err}");
        }
        for other in ["@tsv_extra", "@tsv2"] {
            assert!(
                jq_unsupported_filter_reason(&[other.into()]).is_some(),
                "{other}"
            );
        }
        assert!(parse_jq_expr(".@tsv").is_err());
    }

    #[test]
    fn jq_map_values_keeps_first_output_and_drops_empty() {
        let no_abort = AtomicBool::new(false);
        let ev =
            |filter: &str, doc: &Value| eval_jq(&parse_jq_expr(filter).unwrap(), doc, &no_abort);

        let arr: Value = serde_json::json!([1, 2, 3]);
        assert_eq!(
            ev("map_values(. + 1)", &arr).unwrap(),
            vec![serde_json::json!([2, 3, 4])]
        );
        assert_eq!(
            ev("map_values(select(. != 2))", &arr).unwrap(),
            vec![serde_json::json!([1, 3])]
        );
        assert_eq!(
            ev("map_values(empty)", &arr).unwrap(),
            vec![serde_json::json!([])]
        );
        // Update-assignment semantics: only the first output is kept (`map` keeps both).
        assert_eq!(
            ev("map_values(., . + 10)", &arr).unwrap(),
            vec![serde_json::json!([1, 2, 3])]
        );
        assert_eq!(
            ev("map(., . + 10) | length", &arr).unwrap(),
            vec![serde_json::json!(6)]
        );

        let obj: Value = serde_json::json!({"a": 1, "b": 2, "c": 3});
        assert_eq!(
            ev("map_values(. * 2)", &obj).unwrap(),
            vec![serde_json::json!({"a": 2, "b": 4, "c": 6})]
        );
        assert_eq!(
            ev("map_values(select(. > 1))", &obj).unwrap(),
            vec![serde_json::json!({"b": 2, "c": 3})]
        );
        assert_eq!(
            ev("map_values(select(. > 1)) | keys_unsorted", &obj).unwrap(),
            vec![serde_json::json!(["b", "c"])]
        );
        let nested: Value = serde_json::json!({"x": {"p": 1, "q": 2}, "y": {"p": 3}});
        assert_eq!(
            ev("map_values(del(.p))", &nested).unwrap(),
            vec![serde_json::json!({"x": {"q": 2}, "y": {}})]
        );

        let empty_arr: Value = serde_json::json!([]);
        let empty_obj: Value = serde_json::json!({});
        assert_eq!(
            ev("map_values(.)", &empty_arr).unwrap(),
            vec![serde_json::json!([])]
        );
        assert_eq!(
            ev("map_values(.)", &empty_obj).unwrap(),
            vec![serde_json::json!({})]
        );

        // Scalars and null are not iterable, matching `.[] |= f`; errors inside `f` surface.
        for scalar in [
            serde_json::json!("abc"),
            serde_json::json!(7),
            serde_json::json!(null),
        ] {
            let doc: Value = scalar;
            assert!(ev("map_values(.)", &doc).is_err(), "{doc:?}");
        }
        assert!(ev("map_values(.x)", &arr).is_err());
        assert!(
            parse_jq_expr("map_values").is_err(),
            "map_values requires an argument"
        );

        let aborted = AtomicBool::new(true);
        assert!(eval_jq(&parse_jq_expr("map_values(.)").unwrap(), &arr, &aborted).is_err());
    }

    #[test]
    fn jq_tojson_fromjson_and_trimstr_builtins() {
        let no_abort = AtomicBool::new(false);
        let ev = |filter: &str, doc: &Value| {
            eval_jq(&parse_jq_expr(filter).unwrap(), doc, &no_abort)
        };
        let doc: Value =
            serde_json::json!({"s": "foobar", "j": "{\"a\":[1,2]}", "n": 3, "bad": "{x"});
        assert_eq!(ev(".n | tojson", &doc).unwrap(), vec![serde_json::json!("3")]);
        assert_eq!(ev(".s | tojson", &doc).unwrap(), vec![serde_json::json!("\"foobar\"")]);
        assert_eq!(
            ev(r#"{a: [1, "x"]} | tojson"#, &doc).unwrap(),
            vec![serde_json::json!("{\"a\":[1,\"x\"]}")]
        );
        assert_eq!(ev(".j | fromjson | .a[1]", &doc).unwrap(), vec![serde_json::json!(2)]);
        assert_eq!(
            ev(r#"[1, "x", null] | tojson | fromjson"#, &doc).unwrap(),
            vec![serde_json::json!([1, "x", null])]
        );
        assert!(ev(".bad | fromjson", &doc).is_err());
        assert!(ev(".n | fromjson", &doc).is_err());
        assert_eq!(
            ev(
                r#".s | ltrimstr("foo"), rtrimstr("bar"), ltrimstr("bar"), rtrimstr("foo"), ltrimstr(1)"#,
                &doc
            )
            .unwrap(),
            vec![
                serde_json::json!("bar"),
                serde_json::json!("foo"),
                serde_json::json!("foobar"),
                serde_json::json!("foobar"),
                serde_json::json!("foobar"),
            ]
        );
        assert_eq!(ev(r#".n | ltrimstr("3")"#, &doc).unwrap(), vec![serde_json::json!(3)]);
        assert!(parse_jq_expr("ltrimstr").is_err(), "ltrimstr requires an argument");
    }

    #[test]
    fn jq_cli_interpolates_vars_reads_dev_null_and_labels_unsupported() {
        let dir = std::env::temp_dir().join(format!("fastsh_jq_interp_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("rows.json"), "{\"id\":7}\n{\"id\":8}\n").unwrap();

        let (code, out, err) =
            run_jq_direct(&["-r", "--arg", "x", "hi", r#""\($x)\t\(.id)""#, "rows.json"], &dir);
        assert_eq!(code, 0, "err={err}");
        assert_eq!(out, "hi\t7\nhi\t8\n");

        let (code, out, err) =
            run_jq_direct(&["-c", "--arg", "k", "name", r#"{"\($k)_\(.id)": .id}"#, "rows.json"], &dir);
        assert_eq!(code, 0, "err={err}");
        assert_eq!(out, "{\"name_7\":7}\n{\"name_8\":8}\n");

        // `/dev/null` and `NUL` are empty input files, never path lookups.
        for null_dev in ["/dev/null", "NUL"] {
            let (code, out, err) = run_jq_direct(&[".", null_dev], &dir);
            assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""), "{null_dev}");
            let (code, out, err) = run_jq_direct(&["-c", "-s", ".", null_dev], &dir);
            assert_eq!((code, out.as_str()), (0, "[]\n"), "{null_dev} err={err}");
        }
        let (code, out, err) = run_jq_direct(&["-r", ".id", "rows.json", "/dev/null"], &dir);
        assert_eq!((code, out.as_str()), (0, "7\n8\n"), "err={err}");

        // Unsupported features exit 3 with the prefix the host-`jq` fallback keys on;
        // typos exit 3 with a plain syntax error.
        for filter in ["builtins", r#"include "x"; 1"#] {
            let (code, _, err) = run_jq_direct(&["-n", filter], &dir);
            assert_eq!(code, 3);
            assert!(err.starts_with("jq: unsupported in built-in jq:"), "err={err}");
        }
        let (code, _, err) = run_jq_direct(&["-n", "1 +"], &dir);
        assert_eq!(code, 3);
        assert!(!err.contains("unsupported in built-in jq"), "err={err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outline_and_slice_treat_dev_null_as_empty_and_markdown_uses_shared_fences() {
        let dir = std::env::temp_dir().join(format!("fastsh_outline_devnull_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("doc.md"),
            "# Intro\n```code``` inline span\n\t# tab indented not heading\n## Section Two\n```\n# in fence\n```\n### After\n",
        )
        .unwrap();
        let ctx = test_ctx();

        let (code, out, err) = run_outline_sync(&["doc.md".into()], &dir, &ctx);
        assert_eq!(code, 0, "err={err}");
        assert!(out.contains("doc.md:1: # Intro"), "out={out}");
        assert!(out.contains("doc.md:4: ## Section Two"), "out={out}");
        assert!(out.contains("doc.md:8: ### After"), "out={out}");
        assert!(!out.contains("tab indented"), "out={out}");
        assert!(!out.contains("in fence"), "out={out}");
        assert!(is_markdown_heading("   # three spaces"));
        assert!(!is_markdown_heading("\t# tab"));
        assert!(!is_markdown_heading("    # four spaces"));

        for null_dev in ["/dev/null", "NUL"] {
            let (code, out, err) = run_outline_sync(&[null_dev.into()], &dir, &ctx);
            assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""), "outline {null_dev}");
            let (code, out, err) = run_slice_sync(&[format!("{null_dev}:1-5")], &dir, &ctx);
            assert_eq!(code, 0, "slice {null_dev} err={err}");
            assert!(out.contains("(of 0, past EOF)"), "slice {null_dev} out={out}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outline_max_lines_zero_and_slice_past_eof() {
        let base = std::env::temp_dir().join(format!("fastsh_code_tests_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let rs = base.join("m.rs");
        fs::write(
            &rs,
            "pub fn f1() {}\npub fn f2() {}\npub fn f3() {}\npub fn f4() {}\n",
        )
        .unwrap();

        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
        };
        let (c, out, err) = run_outline_sync(
            &["--max-lines".into(), "0".into(), "m.rs".into()],
            &base,
            &ctx,
        );
        assert_eq!(c, 0, "err: {err}");
        assert!(out.contains("f1"));
        assert!(out.contains("f4"));
        assert!(!out.contains("truncated at"));

        let (sc, sout, serr) = run_slice_sync(&["m.rs:10-20".into()], &base, &ctx);
        assert_eq!(sc, 0, "err: {serr}");
        assert!(sout.contains("past EOF"));

        // jq i64::MIN % -1 must not panic
        let mod_expr = parse_jq_expr("-9223372036854775808 % -1").unwrap();
        assert_eq!(eval_jq(&mod_expr, &Value::Null, &AtomicBool::new(false)).unwrap(), vec![serde_json::json!(0)]);

        // outline includes Rust pub(crate), pub(super), unsafe fn, const fn, but still excludes pub use
        assert!(is_outline_line("rs", "pub(crate) fn helper() {}"));
        assert!(is_outline_line("rs", "pub(super) struct Inner;"));
        assert!(is_outline_line("rs", "unsafe fn danger() {}"));
        assert!(is_outline_line("rs", "const fn cval() -> usize { 1 }"));
        assert!(!is_outline_line("rs", "pub(crate) use foo::bar;"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn slice_prints_several_ranges_of_one_file_and_keeps_odd_file_names() {
        let base = std::env::temp_dir().join(format!("fastsh_slice_multi_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let body: String = (1..=20).map(|n| format!("line{n}\r\n")).collect();
        fs::write(base.join("f.txt"), &body).unwrap();
        fs::write(base.join("issue#12.txt"), "h1\nh2\nh3\n").unwrap();
        fs::write(base.join("a,b.txt"), "c1\nc2\n").unwrap();
        let ctx = test_ctx();
        let run = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
            run_slice_sync(&owned, &base, &ctx)
        };

        // Parser: the last colon splits file from ranges; every selector form works per range.
        assert_eq!(
            parse_slice_spec("f.txt:1-5,10-15", 10),
            Some(("f.txt", vec![(1, 5), (10, 15)]))
        );
        assert_eq!(
            parse_slice_spec("C:/src/m.rs:10-20, 50-60 ,75", 5),
            Some(("C:/src/m.rs", vec![(10, 20), (50, 60), (70, 80)]))
        );
        assert_eq!(
            parse_slice_spec("f.txt:7-", 10),
            Some(("f.txt", vec![(7, 57)]))
        );
        assert_eq!(
            parse_slice_spec("f.txt:0-0,9-3", 10),
            Some(("f.txt", vec![(1, 1), (9, 9)]))
        );
        assert_eq!(
            parse_slice_spec("issue#12.txt:1-5", 10),
            Some(("issue#12.txt", vec![(1, 5)]))
        );
        assert_eq!(
            parse_slice_spec("a,b.txt:2", 1),
            Some(("a,b.txt", vec![(1, 3)]))
        );
        for bad in [
            "f.txt",
            "f.txt:",
            ":1-5",
            "f.txt:1-5,",
            "f.txt:,1-5",
            "f.txt:1-5,,9",
            "f.txt:1-x",
            "f.txt:a,2",
            "f.txt#sym",
        ] {
            assert_eq!(parse_slice_spec(bad, 10), None, "{bad}");
        }

        // One section per range, in the order given, separated by one blank line.
        let (code, out, err) = run(&["f.txt:1-2,10-11,19-99"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            out,
            "==> f.txt:1-2 (of 20) <==\n1: line1\n2: line2\n\n\
             ==> f.txt:10-11 (of 20) <==\n10: line10\n11: line11\n\n\
             ==> f.txt:19-20 (of 20) <==\n19: line19\n20: line20\n"
        );

        // A range past the end is reported in place; the other ranges still print.
        let (code, out, err) = run(&["-N", "f.txt:30-40,3"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            out,
            "==> f.txt:30-40 (of 20, past EOF) <==\n\n\
             ==> f.txt:1-13 (of 20) <==\nline1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11\nline12\nline13\n"
        );
        let (code, out, _) = run(&["-C", "0", "f.txt:5,5"]);
        assert_eq!(
            (code, out.as_str()),
            (
                0,
                "==> f.txt:5-5 (of 20) <==\n5: line5\n\n==> f.txt:5-5 (of 20) <==\n5: line5\n"
            )
        );

        // `#` and `,` in a file name are part of the name, exactly as before.
        let (code, out, err) = run(&["issue#12.txt:2-3", "a,b.txt:1,2-2"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            out,
            "==> issue#12.txt:2-3 (of 3) <==\n2: h2\n3: h3\n\n\
             ==> a,b.txt:1-2 (of 2) <==\n1: c1\n2: c2\n\n\
             ==> a,b.txt:2-2 (of 2) <==\n2: c2\n"
        );

        // A bad or unreadable spec is an error for that spec only, and never leaves a
        // leading blank line in front of the first section that does print.
        let (code, out, err) = run(&["f.txt:1-2,", "missing.txt:1-2", "f.txt:20"]);
        assert_eq!(code, 1);
        assert!(err.contains("slice: invalid spec 'f.txt:1-2,'"), "{err}");
        assert!(err.contains("slice: missing.txt:"), "{err}");
        assert_eq!(out, "==> f.txt:10-20 (of 20) <==\n10: line10\n11: line11\n12: line12\n13: line13\n14: line14\n15: line15\n16: line16\n17: line17\n18: line18\n19: line19\n20: line20\n");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn outline_ruby_declarations_nested_modules_methods_and_operators() {
        let base = std::env::temp_dir().join(format!("fastsh_outline_ruby_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let source = [
            "# def commented_out",          // 1
            "module Billing",               // 2
            "  class Invoice < Record",     // 3
            "    def initialize(total)",    // 4
            "      @total = total",         // 5
            "    end",                      // 6
            "",                             // 7
            "    def self.build = new(0)",  // 8
            "    private def recalculate!", // 9
            "    end",                      // 10
            "",                             // 11
            "    def ==(other)",            // 12
            "    end",                      // 13
            "",                             // 14
            "    def []=(key, value)",      // 15
            "    end",                      // 16
            "  end",                        // 17
            "end",                          // 18
            "",                             // 19
            "  def orphan_helper",          // 20
            "  end",                        // 21
            "",                             // 22
            "        def too_deep",         // 23
            "      end",                    // 24
            "  module NestedModule",        // 25
            "    class InnerClass",         // 26
            "      def deeply_nested",      // 27
            "      end",                    // 28
            "    end",                      // 29
            "  end",                        // 30
        ]
        .join("\n");
        fs::write(base.join("app.rb"), format!("{source}\n")).unwrap();
        let ctx = test_ctx();

        assert!(has_outline_rules("rb"));
        for decl in [
            "  def nested_method",
            "    class Nested; end",
            "class Config<Base",
            "class Api::V2::Client < Base # http",
            "module A::B",
            "def ==(other)",
            "def []=(key, value)",
            "def <=>(other)",
            "def +(other)",
            "def -@",
            "def empty?",
            "def name=(value)",
            "def Config.load(path)",
            "def ready? = @ready",
            "def stop; end",
            "protected def guard",
            "      def six_space_method",
        ] {
            assert!(is_outline_line("rb", decl), "{decl}");
        }
        for not_decl in [
            "class << self",
            "# def commented",
            "module_function :helper",
            "definitely_not_a_declaration = 1",
            "        def too_deep",
            "def",
            "def 3 things",
            "def: see the glossary",
            "def -- a note",
            "def name=~ /x/",
            "class lowercase",
            "class Action is the next topic",
            "module Billing handles invoices",
            "private :helper",
            "end",
        ] {
            assert!(!is_outline_line("rb", not_decl), "{not_decl}");
        }

        let (code, out, err) = run_outline_sync(&["app.rb".into()], &base, &ctx);
        assert_eq!(code, 0, "err={err}");
        assert_eq!(err, "");
        assert_eq!(
            out,
            "app.rb:2: module Billing\n\
             app.rb:3:   class Invoice < Record\n\
             app.rb:4:     def initialize(total)\n\
             app.rb:8:     def self.build = new(0)\n\
             app.rb:9:     private def recalculate!\n\
             app.rb:12:     def ==(other)\n\
             app.rb:15:     def []=(key, value)\n\
             app.rb:20:   def orphan_helper\n\
             app.rb:25:   module NestedModule\n\
             app.rb:26:     class InnerClass\n\
             app.rb:27:       def deeply_nested\n"
        );

        let (code, out, err) = run_outline_sync(
            &["--match".into(), "def ".into(), "app.rb".into()],
            &base,
            &ctx,
        );
        assert_eq!(code, 0, "err={err}");
        assert_eq!(
            out,
            "app.rb:4:     def initialize(total)\n\
             app.rb:8:     def self.build = new(0)\n\
             app.rb:9:     private def recalculate!\n\
             app.rb:12:     def ==(other)\n\
             app.rb:15:     def []=(key, value)\n\
             app.rb:20:   def orphan_helper\n\
             app.rb:27:       def deeply_nested\n"
        );

        // `looks_like_code_symbol` sees lines of unknown origin: Ruby declarations count,
        // and a `def` counts only when a method name follows it (Python and Ruby alike).
        for symbol in [
            "def initialize(total)",
            "  def self.build = new(0)",
            "def parse(text):",
            "    async def fetch(url):",
            "module Billing",
            "class Invoice < Record",
            "class Parser:",
            "pub fn run() {}",
        ] {
            assert!(looks_like_code_symbol(symbol), "{symbol}");
        }
        for prose in [
            "def: see the glossary",
            "def 3 things",
            "def -- a note",
            "async def 2 calls",
            "module Billing handles invoices",
            "end",
        ] {
            assert!(!looks_like_code_symbol(prose), "{prose}");
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn outline_match_filters_declarations_before_the_line_limit() {
        let base = std::env::temp_dir().join(format!("fastsh_outline_match_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let file = "path_only.rs";
        let mut source: String = (0..200).map(|i| format!("fn filler_{i}() {{}}\n")).collect();
        source.push_str("pub fn pick_one() {\n    body_only();\n}\npub fn pick_two() {}\n");
        fs::write(base.join(file), source).unwrap();
        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
        };
        let run = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|&s| s.to_owned()).collect();
            run_outline_sync(&args, &base, &ctx)
        };

        let (code, out, err) = run(&[file]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("filler_199") && out.contains("truncated at 200"));
        assert!(!out.contains("pick_one"));

        let pattern = r"^pub fn pick_(one|two)\(\)";
        let (code, out, err) = run(&["--match", pattern, "-n", "1", file]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out.lines().next(), Some("path_only.rs:201: pub fn pick_one()"));
        assert!(out.contains("truncated at 1") && !out.contains("pick_two"));

        let (code, out, err) = run(&["-n", "0", "--match", pattern, file]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            out,
            "path_only.rs:201: pub fn pick_one()\npath_only.rs:204: pub fn pick_two() {}\n"
        );
        assert_eq!(
            run(&["--match", "path_only|body_only", file]),
            (0, String::new(), String::new())
        );

        let (code, out, err) = run(&["--match", "[", "missing.rs"]);
        assert_eq!(code, 1);
        assert!(
            out.is_empty() && err.contains("regex") && !err.contains("missing.rs"),
            "{err}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn outline_strips_utf8_bom_on_line_one_and_jq_respects_abort() {
        let base = std::env::temp_dir().join(format!("fastsh_code_bom_abort_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let rs = base.join("bom.rs");
        fs::write(&rs, "\u{FEFF}pub fn bom_first_line() {}\npub fn second_line() {}\n").unwrap();

        let ctx = ExecCtx {
            stats: Arc::new(crate::shell::ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
        };
        let (c, out, err) = run_outline_sync(&["bom.rs".into()], &base, &ctx);
        assert_eq!(c, 0, "err: {err}");
        assert!(out.contains("bom.rs:1: pub fn bom_first_line()"), "out: {out}");
        assert!(out.contains("bom.rs:2: pub fn second_line()"), "out: {out}");
        assert!(!out.contains('\u{FEFF}'));

        let expr = parse_jq_expr(".[]").unwrap();
        let doc: Value = serde_json::json!([1, 2, 3]);
        let aborted = AtomicBool::new(true);
        assert!(eval_jq(&expr, &doc, &aborted).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn jq_pratt_64bit_streams_and_flag_edge_cases() {
        let no_abort = AtomicBool::new(false);

        // 1. Exact 64-bit integer equality & arithmetic (9007199254740992 != 9007199254740993)
        let neq = parse_jq_expr("9007199254740992 != 9007199254740993").unwrap();
        assert_eq!(eval_jq(&neq, &Value::Null, &no_abort).unwrap(), vec![serde_json::json!(true)]);

        let eq = parse_jq_expr("9007199254740992 == 9007199254740993").unwrap();
        assert_eq!(eval_jq(&eq, &Value::Null, &no_abort).unwrap(), vec![serde_json::json!(false)]);

        let add64 = parse_jq_expr("9007199254740992 + 1 == 9007199254740993").unwrap();
        assert_eq!(eval_jq(&add64, &Value::Null, &no_abort).unwrap(), vec![serde_json::json!(true)]);

        // 2. [1,2,3] | add -> 6 (exact integer, not 6.0)
        let add_expr = parse_jq_expr("[1,2,3] | add").unwrap();
        let add_res = eval_jq(&add_expr, &Value::Null, &no_abort).unwrap();
        assert_eq!(add_res, vec![serde_json::json!(6)]);
        assert_eq!(serde_json::to_string(&add_res[0]).unwrap(), "6");

        // 3. Array subtraction `. - [2]`
        let arr_sub = parse_jq_expr(". - [2]").unwrap();
        let arr_in: Value = serde_json::json!([1, 2, 3, 2]);
        assert_eq!(
            eval_jq(&arr_sub, &arr_in, &no_abort).unwrap(),
            vec![serde_json::json!([1, 3])]
        );

        // 4. Multi-value stream BinOp and ObjCtor
        let stream_binop = parse_jq_expr("(1, 2) + (10, 20)").unwrap();
        assert_eq!(
            eval_jq(&stream_binop, &Value::Null, &no_abort).unwrap(),
            vec![
                // jq iterates the right operand in the outer loop.
                serde_json::json!(11),
                serde_json::json!(12),
                serde_json::json!(21),
                serde_json::json!(22),
            ]
        );

        let stream_obj = parse_jq_expr("{a: (1, 2), b: (3, 4)}").unwrap();
        assert_eq!(
            eval_jq(&stream_obj, &Value::Null, &no_abort).unwrap(),
            vec![
                serde_json::json!({"a": 1, "b": 3}),
                serde_json::json!({"a": 1, "b": 4}),
                serde_json::json!({"a": 2, "b": 3}),
                serde_json::json!({"a": 2, "b": 4}),
            ]
        );

        // 5. Fail-closed jq syntax errors (exit 3)
        for bad in ["", "1 +", "((1)", "unknown_func", "\"unterminated", "select()"] {
            assert!(parse_jq_expr(bad).is_err(), "expected error for `{bad}`");
        }
        let bad_cli = crate::shell::run_command("printf '{}' | jq '1 +'", None, None)
            .await
            .unwrap();
        assert_eq!(bad_cli.exit_code, 3);

        // 6. jq -rcs short cluster, slice -C5 / --context=5, outline --max-lines invalid numbers
        let jq_rcs = crate::shell::run_command(
            "printf '{\"x\":\"a\"}\\n{\"x\":\"b\"}\\n' | jq -rcs '.[1].x'",
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(jq_rcs.exit_code, 0, "stderr: {}", jq_rcs.stderr);
        assert_eq!(jq_rcs.stdout.trim(), "b");

        let base = std::env::temp_dir().join(format!("fastsh_code_t2_flags_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let file = base.join("sample.rs");
        fs::write(&file, "fn f1() {}\nfn f2() {}\nfn f3() {}\nfn f4() {}\nfn f5() {}\n").unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let slice_c5 = crate::shell::run_command("slice -C1 sample.rs:3", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(slice_c5.exit_code, 0, "stderr: {}", slice_c5.stderr);
        assert!(slice_c5.stdout.contains("2: fn f2()"));
        assert!(slice_c5.stdout.contains("4: fn f4()"));
        assert!(!slice_c5.stdout.contains("5: fn f5()"));

        let slice_eq = crate::shell::run_command("slice --context=1 sample.rs:3", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(slice_eq.exit_code, 0, "stderr: {}", slice_eq.stderr);
        assert!(slice_eq.stdout.contains("2: fn f2()"));

        for bad_flag_cmd in [
            "slice -C -1 sample.rs:1",
            "slice --context=abc sample.rs:1",
            "outline --max-lines=-1 sample.rs",
            "outline --max-lines abc sample.rs",
        ] {
            let r = crate::shell::run_command(bad_flag_cmd, Some(&cwd_str), None)
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "expected error for `{bad_flag_cmd}`");
        }

        crate::workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn outline_uses_workspace_walk_gitignore_hint_and_root_fence() {
        let base = std::env::temp_dir().join(format!("fastsh_outline_walk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let outside = base.join("outside");
        fs::create_dir_all(repo.join("src").join("ignored_sub")).unwrap();
        fs::create_dir_all(repo.join("ignored_dir")).unwrap();
        fs::create_dir_all(repo.join(".hidden_dir")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        fs::write(repo.join(".gitignore"), "ignored_dir/\nignored_sub/\n").unwrap();
        fs::write(repo.join("src").join("lib.rs"), "pub fn visible_api() {}\n").unwrap();
        fs::write(
            repo.join("src").join("ignored_sub").join("skip.rs"),
            "pub fn ignored_sub_api() {}\n",
        )
        .unwrap();
        fs::write(
            repo.join("ignored_dir").join("skip.rs"),
            "pub fn ignored_dir_api() {}\n",
        )
        .unwrap();
        fs::write(
            repo.join(".hidden_dir").join("secret.rs"),
            "pub fn hidden_api() {}\n",
        )
        .unwrap();
        fs::write(outside.join("secret.rs"), "pub fn outside_secret() {}\n").unwrap();

        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_file(
            outside.join("secret.rs"),
            repo.join("src").join("escape.rs"),
        );

        let repo_str = repo.to_string_lossy().into_owned();
        let cold = crate::shell::run_command_with_root("outline .", Some(&repo_str), None, Some(&repo))
            .await
            .unwrap();
        assert_eq!(cold.exit_code, 0, "stderr: {}", cold.stderr);
        assert!(cold.stdout.contains("visible_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("ignored_dir_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("ignored_sub_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("hidden_api"), "cold: {}", cold.stdout);
        assert!(!cold.stdout.contains("outside_secret"), "cold: {}", cold.stdout);
        assert!(
            cold.hint.as_deref().unwrap_or("").contains("hidden/ignored skipped"),
            "hint: {:?}",
            cold.hint
        );

        let warm = crate::shell::run_command_with_root("outline .", Some(&repo_str), None, Some(&repo))
            .await
            .unwrap();
        assert_eq!(warm.exit_code, 0, "stderr: {}", warm.stderr);
        assert_eq!(warm.stdout, cold.stdout);
        assert!(
            warm.hint.as_deref().unwrap_or("").contains("hidden/ignored skipped"),
            "warm hint: {:?}",
            warm.hint
        );

        // Ancestor `.gitignore` discovery when walking subdirectory `src/`
        let sub_str = repo.join("src").to_string_lossy().into_owned();
        let sub = crate::shell::run_command("outline .", Some(&sub_str), None)
            .await
            .unwrap();
        assert_eq!(sub.exit_code, 0, "stderr: {}", sub.stderr);
        assert!(sub.stdout.contains("visible_api"), "sub: {}", sub.stdout);
        assert!(!sub.stdout.contains("ignored_sub_api"), "sub: {}", sub.stdout);

        crate::workspace_cache::global().unwatch_root(&repo);
        crate::workspace_cache::global().unwatch_root(&repo.join("src"));
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn jq_null_input_alternative_operator_and_code_help_flags() {
        let no_abort = AtomicBool::new(false);

        // 1. jq alternative operator `//` semantics, precedence, and short-circuiting
        let doc: Value = serde_json::json!({
            "hooks": null,
            "flag": false,
            "zero": 0,
            "empty_str": "",
            "nested": {"b": "val"}
        });
        for (expr, expected) in [
            (r#".hooks // "none""#, vec![serde_json::json!("none")]),
            (r#".flag // "none""#, vec![serde_json::json!("none")]),
            (r#".zero // "none""#, vec![serde_json::json!(0)]),
            (r#".empty_str // "none""#, vec![serde_json::json!("")]),
            (r#".hooks // .flag // .nested.b // "fb""#, vec![serde_json::json!("val")]),
            (r#"empty // "fallback""#, vec![serde_json::json!("fallback")]),
            (r#"(null, 1, false, 2) // 9"#, vec![serde_json::json!(1), serde_json::json!(2)]),
            (r#"(null, false) // 9"#, vec![serde_json::json!(9)]),
            (r#"1 // (1 / 0)"#, vec![serde_json::json!(1)]),
            (r#"{h: (.hooks // "none"), z: .zero // 99}"#, vec![serde_json::json!({"h": "none", "z": 0})]),
            (r#"1, null // 2"#, vec![serde_json::json!(1), serde_json::json!(2)]),
        ] {
            let ast = parse_jq_expr(expr).unwrap();
            assert_eq!(eval_jq(&ast, &doc, &no_abort).unwrap(), expected, "expr: {expr}");
        }

        // 2. jq -n / --null-input via CLI without stdin
        let jq_n = crate::shell::run_command(r#"jq -n '{"a": 1, "b": (null // "fb")}'"#, None, None)
            .await
            .unwrap();
        assert_eq!(jq_n.exit_code, 0, "stderr: {}", jq_n.stderr);
        let parsed_val: Value = serde_json::from_str(&jq_n.stdout).unwrap();
        assert_eq!(parsed_val, serde_json::json!({"a": 1, "b": "fb"}));

        let jq_long_n = crate::shell::run_command(r#"jq --null-input -c '{x: (2 + 3)}'"#, None, None)
            .await
            .unwrap();
        assert_eq!(jq_long_n.exit_code, 0, "stderr: {}", jq_long_n.stderr);
        assert_eq!(jq_long_n.stdout.trim(), r#"{"x":5}"#);

        // 3. --help / -h exits 0 cleanly for jq, outline, slice
        for cmd in [
            "jq --help",
            "jq -h",
            "outline --help",
            "outline -h",
            "slice --help",
            "slice -h",
        ] {
            let r = crate::shell::run_command(cmd, None, None).await.unwrap();
            assert_eq!(r.exit_code, 0, "cmd={cmd} stderr={}", r.stderr);
            assert!(r.stdout.starts_with("usage: "), "cmd={cmd} out={}", r.stdout);
            assert!(r.stderr.is_empty(), "cmd={cmd} stderr={}", r.stderr);
        }
    }

    #[tokio::test]
    async fn jq_deep_chains_reject_cleanly_and_drop_iteratively() {
        // 1. Moderate valid chain succeeds
        let ok_sum = vec!["1"; 33].join("+");
        let r_ok = crate::shell::run_command(&format!("jq -n '{ok_sum}'"), None, None)
            .await
            .unwrap();
        assert_eq!(r_ok.exit_code, 0, "stderr={}", r_ok.stderr);
        assert_eq!(r_ok.stdout.trim(), "33");

        // 2. Reported 13,000 `+` chain + sibling postfix/elif/cross-precedence chains fail cleanly
        let plus_13k = vec!["1"; 13_001].join("+");
        assert!(parse_jq_expr(&plus_13k).is_err());
        let r_plus = crate::shell::run_command(&format!("jq -n '{plus_13k}'"), None, None)
            .await
            .unwrap();
        assert_eq!(r_plus.exit_code, 3, "stderr={}", r_plus.stderr);
        assert!(r_plus.stderr.contains("maximum depth"), "stderr={}", r_plus.stderr);

        let dot_13k = ".a".repeat(13_000);
        assert!(parse_jq_expr(&dot_13k).is_err());

        let idx_13k = format!(".{}", "[0]".repeat(13_000));
        assert!(parse_jq_expr(&idx_13k).is_err());

        let elif_5k = format!(
            "if false then 1 {}else 2 end",
            "elif false then 1 ".repeat(5_000)
        );
        assert!(parse_jq_expr(&elif_5k).is_err());

        // Cross-precedence stacking (40 `*` + 40 `+` = height > MAX_JQ_DEPTH) must not bypass height limit
        let cross_prec = format!(
            "{}+{}",
            vec!["1"; 41].join("*"),
            vec!["1"; 40].join("+")
        );
        assert!(parse_jq_expr(&cross_prec).is_err());

        // 3. Tight-stack guard (512 KiB in debug -> guarantees wide ARM64 2 MiB headroom)
        std::thread::Builder::new()
            .name("jq_tight_stack".into())
            .stack_size(512 * 1024)
            .spawn(|| {
                let parens = format!("{}.{}", "(".repeat(200), ")".repeat(200));
                assert!(parse_jq_expr(&parens).is_err());
                let bracks = format!("{}.{}", "[".repeat(200), "]".repeat(200));
                assert!(parse_jq_expr(&bracks).is_err());
                let negs = format!("{}1", "-".repeat(200));
                assert!(parse_jq_expr(&negs).is_err());
                let objs = format!("{}1{}", "{a:".repeat(200), "}".repeat(200));
                assert!(parse_jq_expr(&objs).is_err());
                let ifs = format!("{}1{}", "if true then ".repeat(200), " end".repeat(200));
                assert!(parse_jq_expr(&ifs).is_err());

                // `del(...)`, `map_values(...)` and `@tsv`: deep nesting is rejected by the
                // same depth limit instead of recursing.
                let dels = format!("{}.a{}", "del(".repeat(200), ")".repeat(200));
                assert!(parse_jq_expr(&dels).is_err());
                let map_vals = format!("{}.{}", "map_values(".repeat(200), ")".repeat(200));
                assert!(parse_jq_expr(&map_vals).is_err());
                let tsv_arrays = format!("{}@tsv{}", "[".repeat(200), "]".repeat(200));
                assert!(parse_jq_expr(&tsv_arrays).is_err());
                let long_del = format!("del({})", ".a".repeat(13_000));
                assert!(parse_jq_expr(&long_del).is_err());

                // A long literal path is applied without native recursion trouble.
                let deep_del = parse_jq_expr(&format!("del({})", ".a".repeat(48))).unwrap();
                let mut doc = Value::from(1);
                for _ in 0..48 {
                    doc = serde_json::json!({ "a": doc });
                }
                let no_abort = AtomicBool::new(false);
                let deleted = eval_jq(&deep_del, &doc, &no_abort).unwrap();
                assert_ne!(deleted[0], doc);

                // Nested `map_values` evaluation: one evaluator frame plus one helper frame
                // per level.
                const NEST: usize = 6;
                let nested_filter =
                    format!("{}(. + 1){}", "map_values(".repeat(NEST), ")".repeat(NEST));
                let mut nested_doc = Value::from(1);
                let mut expected = serde_json::json!(2);
                for _ in 0..NEST {
                    nested_doc = Value::Array(vec![nested_doc]);
                    expected = serde_json::json!([expected]);
                }
                let nested_expr = parse_jq_expr(&nested_filter).unwrap();
                assert_eq!(
                    eval_jq(&nested_expr, &nested_doc, &no_abort).unwrap(),
                    vec![expected]
                );
                let tsv = parse_jq_expr(".[0] | @tsv").unwrap();
                let rows: Value = serde_json::json!([["a\tb", 1]]);
                assert_eq!(
                    eval_jq(&tsv, &rows, &no_abort).unwrap(),
                    vec![serde_json::json!("a\\tb\t1")]
                );
            })
            .unwrap()
            .join()
            .unwrap();

        // 4. A filter that builds a very deep value neither overflows while printing
        // nor while dropping it.
        let deep = crate::shell::run_command(
            "jq -n 'reduce range(100000) as $i (null; [.])'",
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(deep.exit_code, 5, "stderr={}", deep.stderr);
        assert!(deep.stderr.contains("too deeply nested"), "{}", deep.stderr);
    }

    #[tokio::test]
    async fn wave2_jq_order_group_flatten_and_outline_cs_java_kt_md_hints() {
        let dir = std::env::temp_dir().join(format!("fastsh_wave2_code_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cwd_s = dir.to_string_lossy().to_string();

        // 1. jq key insertion order, keys vs keys_unsorted, -S recursive sort, and >16-key map
        let r_ord = crate::shell::run_command(
            r#"printf '{"z":1,"a":2,"m":3}' | jq -c '.'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_ord.exit_code, 0, "stderr={}", r_ord.stderr);
        assert_eq!(r_ord.stdout.trim(), r#"{"z":1,"a":2,"m":3}"#);

        let r_unsorted = crate::shell::run_command(
            r#"printf '{"z":1,"a":2,"m":3}' | jq -c 'keys_unsorted'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_unsorted.stdout.trim(), r#"["z","a","m"]"#);

        let r_sort = crate::shell::run_command(
            r#"printf '{"z":{"b":1,"a":2},"a":3}' | jq -S -c '.'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_sort.stdout.trim(), r#"{"a":3,"z":{"a":2,"b":1}}"#);

        // Large (>16 key) object exercises lazy HashMap index while keeping insertion order
        let pairs: Vec<String> = (0..25).rev().map(|i| format!(r#""k{i:02}":{i}"#)).collect();
        let big_json = format!("{{{}}}", pairs.join(","));
        fs::write(dir.join("big.json"), &big_json).unwrap();
        let r_big = crate::shell::run_command(
            "jq -c 'keys_unsorted[0], .k00, .k24' big.json",
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_big.exit_code, 0, "stderr={}", r_big.stderr);
        assert_eq!(r_big.stdout.replace("\r\n", "\n"), "\"k24\"\n0\n24\n");

        // 2. jq structural group_by (1 vs "1", stable order, object key order equivalence)
        let r_grp = crate::shell::run_command(
            r#"printf '[{"k":"1","v":1},{"k":1,"v":2},{"k":"1","v":3}]' | jq -c 'group_by(.k)'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_grp.exit_code, 0, "stderr={}", r_grp.stderr);
        assert_eq!(
            r_grp.stdout.trim(),
            r#"[[{"k":1,"v":2}],[{"k":"1","v":1},{"k":"1","v":3}]]"#
        );

        // 3. jq recursive flatten and flatten(depth) + negative depth error
        let r_flat = crate::shell::run_command(
            r#"printf '[1,[2,[3,[4]]]]' | jq -c 'flatten, flatten(1), flatten(2)'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_flat.exit_code, 0, "stderr={}", r_flat.stderr);
        assert_eq!(
            r_flat.stdout.replace("\r\n", "\n"),
            "[1,2,3,4]\n[1,2,[3,[4]]]\n[1,2,3,[4]]\n"
        );

        let r_flat_neg = crate::shell::run_command(
            r#"printf '[1,[2]]' | jq -c 'flatten(-1)'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_ne!(r_flat_neg.exit_code, 0);

        // 4. outline C#, Java, Kotlin, Markdown (explicit + fence skip), and unsupported-ext hint
        fs::write(
            dir.join("Sample.cs"),
            "namespace App.Core;\n[Serializable] public sealed class Engine {\n    public record struct Point(int X, int Y);\n    public delegate Task<int> Handler(string s);\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("App.java"),
            "package com.example;\n@SuppressWarnings(\"all\") public record User(String name) {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("Main.kt"),
            "package demo\ndata class Item(val id: Int)\nsuspend fun <T> load(x: T) {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("GUIDE.md"),
            "# Title\n```sh\n# not a heading\n```\n## Section Two\n",
        )
        .unwrap();
        fs::write(dir.join("notes.xyz"), "plain text only\n").unwrap();

        let r_cs = crate::shell::run_command("outline Sample.cs", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r_cs.exit_code, 0);
        assert!(r_cs.stdout.contains("namespace App.Core;"), "out={}", r_cs.stdout);
        assert!(r_cs.stdout.contains("class Engine"), "out={}", r_cs.stdout);
        assert!(r_cs.stdout.contains("record struct Point"), "out={}", r_cs.stdout);
        assert!(r_cs.stdout.contains("delegate Task<int> Handler"), "out={}", r_cs.stdout);

        let r_jv = crate::shell::run_command("outline App.java Main.kt GUIDE.md", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r_jv.exit_code, 0);
        assert!(r_jv.stdout.contains("record User"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("data class Item"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("suspend fun <T> load"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("# Title"), "out={}", r_jv.stdout);
        assert!(r_jv.stdout.contains("## Section Two"), "out={}", r_jv.stdout);
        assert!(!r_jv.stdout.contains("# not a heading"), "fenced comment leaked: {}", r_jv.stdout);
        assert!(!looks_like_code_symbol("# Title"), "Markdown heading must not pollute looks_like_code_symbol");

        let r_unsup = crate::shell::run_command("outline notes.xyz", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r_unsup.exit_code, 0);
        assert!(r_unsup.stdout.is_empty());
        assert!(
            r_unsup.stderr.contains("outline: no outline rules for .xyz"),
            "stderr={}",
            r_unsup.stderr
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn jq_arg_and_argjson_variable_bindings_issue104() {
        let dir = std::env::temp_dir().join(format!("fastsh_jq_args104_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cwd_s = dir.to_string_lossy().to_string();

        // 1. Exact Issue #104 repros (single-quoted, double-quoted escaped \$x, Codex CLI JSONL range)
        let r1 = crate::shell::run_command(
            r#"echo '{"a":1}' | jq --argjson x 1 '.a == $x'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r1.exit_code, 0, "stderr={}", r1.stderr);
        assert!(r1.used_builtin);
        assert_eq!(r1.stdout.trim(), "true");

        let r2 = crate::shell::run_command(
            r#"echo '{"a":"hi"}' | jq --arg x hi '.a == $x'"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r2.exit_code, 0, "stderr={}", r2.stderr);
        assert!(r2.used_builtin);
        assert_eq!(r2.stdout.trim(), "true");

        let r3 = crate::shell::run_command(
            r#"echo "{\"a\":1}" | jq --argjson x 1 ".a == \$x""#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r3.exit_code, 0, "stderr={}", r3.stderr);
        assert!(r3.used_builtin);
        assert_eq!(r3.stdout.trim(), "true");

        fs::write(
            dir.join("data.jsonl"),
            "{\"ts\":1796756000}\n{\"ts\":1796756273}\n{\"ts\":1796757000}\n{\"ts\":1796757481}\n{\"ts\":1796758000}\n",
        )
        .unwrap();
        let r4 = crate::shell::run_command(
            r#"jq -s --argjson start 1796756273 --argjson end 1796757481 '([.[] | select(.ts >= $start and .ts <= $end)]) | length' data.jsonl"#,
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r4.exit_code, 0, "stderr={}", r4.stderr);
        assert!(r4.used_builtin);
        assert_eq!(r4.stdout.trim(), "3");

        // 2. Types, dash-prefixed values, dynamic keys, shorthand `{$a, $b}`, `$ARGS.named`, overrides, trailing flags
        let cases = [
            (r#"jq --argjson n -5 -n '$n + 10'"#, "5"),
            (r#"jq --arg flag -v -nc '$flag'"#, "\"-v\""),
            (
                r#"jq --argjson obj '{"k":[10,20]}' -n '$obj.k[1]'"#,
                "20",
            ),
            (
                r#"jq --argjson b true --argjson nl null --argjson f 1.5 -nc '[$b, $nl, $f]'"#,
                "[true,null,1.5]",
            ),
            (
                r#"jq --arg k foo --argjson v 9 -nc '{($k): $v}'"#,
                "{\"foo\":9}",
            ),
            (
                r#"jq --arg a hi --argjson b 2 -nc '{$a, $b}'"#,
                "{\"a\":\"hi\",\"b\":2}",
            ),
            (
                r#"jq --arg a hi --argjson b 2 -nc '$ARGS.named'"#,
                "{\"a\":\"hi\",\"b\":2}",
            ),
            // jq 1.7: the first binding of a duplicated name wins
            (
                r#"jq --arg x first --argjson x 99 -nc '$x, $ARGS.named'"#,
                "\"first\"\n{\"x\":\"first\"}",
            ),
            (
                r#"jq --argjson x 99 --arg x last -nc '$x'"#,
                "99",
            ),
            // `$ARGS` stays built-in; a user `ARGS` binding only lands in `named`
            (
                r#"jq --arg ARGS foo -nc '$ARGS'"#,
                "{\"positional\":[],\"named\":{\"ARGS\":\"foo\"}}",
            ),
            // Non-identifier names are accepted and reachable via `$ARGS.named`
            (
                r#"jq --arg 1bad foo --arg my-key v -nc '$ARGS.named'"#,
                "{\"1bad\":\"foo\",\"my-key\":\"v\"}",
            ),
            // `{$k: v}` uses the value of `$k` as the key; `$x?` is a plain lookup
            (r#"jq --arg a k -nc '{$a: 2}'"#, "{\"k\":2}"),
            (r#"jq --argjson x '[1]' -nc '$x?, $x[0]?, -$x[0]'"#, "[1]\n1\n-1"),
            (r#"jq --arg if 1 -nc '$if'"#, "\"1\""),
            (r#"jq -nc '$x' --arg x after"#, "\"after\""),
        ];
        for (cmd, expected) in cases {
            let res = crate::shell::run_command(cmd, Some(&cwd_s), None)
                .await
                .unwrap();
            assert_eq!(res.exit_code, 0, "cmd={cmd} stderr={}", res.stderr);
            assert!(res.used_builtin, "cmd={cmd} fell back to external");
            assert_eq!(res.stdout.trim(), expected, "cmd={cmd}");
        }

        // 3. Invalid JSON, missing values, undefined vars, bare `$`, non-string `{$k: v}` key.
        // `PATH=""` pins the built-in so a host `jq` on PATH cannot take the fallback.
        let err_cases = [
            (r#"jq -n --argjson x '{bad' '$x'"#, 2, "invalid JSON"),
            (r#"jq -n --argjson x '1 2' '$x'"#, 2, "invalid JSON"),
            (r#"jq -n --argjson x '' '$x'"#, 2, "invalid JSON"),
            ("jq --arg x", 2, "requires 2 arguments"),
            ("jq --argjson", 2, "requires 2 arguments"),
            (r#"jq -n --arg 1bad foo '$1bad'"#, 3, "expected variable name"),
            (r#"jq -n --arg ARGS foo '$ARGS == "foo"' -e"#, 1, ""),
            (r#"jq -n '$nope'"#, 3, "$nope is not defined"),
            (r#"printf '' | PATH="" jq '$nope'"#, 3, "$nope is not defined"),
            ("jq -n '$'", 3, "expected variable name"),
            (r#"jq -n --argjson a 1 '{$a: 2}'"#, 5, "Cannot use number (1) as object key"),
        ];
        for (cmd, code, needle) in err_cases {
            let cmd = if cmd.starts_with("printf") {
                cmd.to_string()
            } else {
                format!("PATH=\"\" {cmd}")
            };
            let res = crate::shell::run_command(&cmd, Some(&cwd_s), None)
                .await
                .unwrap();
            assert_eq!(res.exit_code, code, "cmd={cmd} stderr={}", res.stderr);
            assert!(
                res.stderr.contains(needle),
                "cmd={cmd} expected {needle:?} in stderr={:?}",
                res.stderr
            );
        }

        // 4. Help output lists `--arg` and `--argjson`
        let r_help = crate::shell::run_command("jq --help", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(r_help.exit_code, 0);
        assert!(r_help.stdout.contains("--arg <name> <val>"), "out={}", r_help.stdout);
        assert!(r_help.stdout.contains("--argjson <name> <val>"), "out={}", r_help.stdout);

        // 5. Filters beyond the built-in subset fall back to a host `jq` (with stdin intact);
        //    compilable filters stay built-in and depth-limit rejections stay fail-closed.
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(
            bin_dir.join("jq.cmd"),
            "@echo off\r\nset /p LINE=\r\necho external_jq %* stdin=%LINE%\r\n",
        )
        .unwrap();
        let path_prefix = format!(
            "{};{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let r_fb = crate::shell::run_command(
            &format!(r#"echo piped_in | PATH="{path_prefix}" jq --arg x hi 'builtins, $x'"#),
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_fb.exit_code, 0, "stderr={}", r_fb.stderr);
        assert!(r_fb.used_external, "stderr={}", r_fb.stderr);
        assert!(r_fb.stdout.contains("external_jq"), "out={}", r_fb.stdout);
        assert!(r_fb.stdout.contains("stdin=piped_in"), "out={}", r_fb.stdout);
        let hint = r_fb.hint.unwrap_or_default();
        assert!(hint.contains("unsupported jq filter"), "hint={hint}");

        let r_env = crate::shell::run_command(
            &format!(r#"PATH="{path_prefix}" jq -n 'builtins'"#),
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert!(r_env.used_external, "stderr={}", r_env.stderr);
        assert!(r_env.stdout.contains("external_jq"), "out={}", r_env.stdout);

        let r_native = crate::shell::run_command(
            &format!(r#"PATH="{path_prefix}" jq --arg x hi -n '$x'"#),
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_native.exit_code, 0, "stderr={}", r_native.stderr);
        assert!(!r_native.used_external);
        assert_eq!(r_native.stdout.trim(), "\"hi\"");

        let deep = vec!["1"; 13_001].join("+");
        let r_deep = crate::shell::run_command(
            &format!(r#"PATH="{path_prefix}" jq -n '{deep}'"#),
            Some(&cwd_s),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_deep.exit_code, 3, "stderr={}", r_deep.stderr);
        assert!(!r_deep.used_external);
        assert!(r_deep.stderr.contains("maximum depth"), "stderr={}", r_deep.stderr);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn outline_match_diagnostics_and_positive_glob_parity_when_warm() {
        let dir = std::env::temp_dir().join(format!(
            "fastsh_outline_diag_parity_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);

        // Case 1: Mixed code + Markdown directory suppresses Markdown heading even after warming.
        let d1 = dir.join("mixed");
        fs::create_dir_all(&d1).unwrap();
        fs::write(d1.join("a.rs"), "fn other() {}\n").unwrap();
        fs::write(d1.join("b.md"), "# needle\n").unwrap();
        let d1_s = d1.to_string_lossy().to_string();
        let _ = crate::shell::run_command("rg other .", Some(&d1_s), None)
            .await
            .unwrap();
        let r1 = crate::shell::run_command("outline --match needle .", Some(&d1_s), None)
            .await
            .unwrap();
        assert_eq!(r1.exit_code, 0);
        assert!(
            r1.stdout.is_empty(),
            "mixed code+md dir must suppress Markdown heading: {}",
            r1.stdout
        );
        workspace_cache::global().unwatch_root(&d1);

        // Case 2: Binary .xyz must NOT emit unsupported-extension warning.
        let d2 = dir.join("bin_xyz");
        fs::create_dir_all(&d2).unwrap();
        fs::write(d2.join("a.xyz"), b"a\0abc").unwrap();
        let d2_s = d2.to_string_lossy().to_string();
        let _ = crate::shell::run_command("rg foo .", Some(&d2_s), None)
            .await
            .unwrap();
        let r2 = crate::shell::run_command("outline --match needle .", Some(&d2_s), None)
            .await
            .unwrap();
        assert!(
            r2.stderr.is_empty(),
            "binary .xyz must not spuriously warn: {}",
            r2.stderr
        );
        workspace_cache::global().unwatch_root(&d2);

        // Case 3: Text .xyz with generic declaration `fn foo() {}` must NOT warn.
        let d3 = dir.join("generic_xyz");
        fs::create_dir_all(&d3).unwrap();
        fs::write(d3.join("a.xyz"), "fn foo() {}\n").unwrap();
        let d3_s = d3.to_string_lossy().to_string();
        let _ = crate::shell::run_command("rg foo .", Some(&d3_s), None)
            .await
            .unwrap();
        let r3 = crate::shell::run_command("outline --match needle .", Some(&d3_s), None)
            .await
            .unwrap();
        assert!(
            r3.stderr.is_empty(),
            "text .xyz with generic fn declaration must not warn: {}",
            r3.stderr
        );
        workspace_cache::global().unwatch_root(&d3);

        // Case 4: Plain .xyz beside Markdown with ONLY fenced `~~~` heading MUST warn.
        let d4 = dir.join("fenced_md");
        fs::create_dir_all(&d4).unwrap();
        fs::write(d4.join("a.xyz"), "plain text only\n").unwrap();
        fs::write(d4.join("a.md"), "~~~\n# foo\n~~~\n").unwrap();
        let d4_s = d4.to_string_lossy().to_string();
        let _ = crate::shell::run_command("rg foo .", Some(&d4_s), None)
            .await
            .unwrap();
        let r4 = crate::shell::run_command("outline --match needle .", Some(&d4_s), None)
            .await
            .unwrap();
        assert!(
            r4.stderr.contains(".xyz"),
            "plain .xyz beside fenced-only .md must warn: {}",
            r4.stderr
        );
        workspace_cache::global().unwatch_root(&d4);

        // Case 5: `--max-lines 1` bounds output accurately.
        let d5 = dir.join("trunc");
        fs::create_dir_all(&d5).unwrap();
        fs::write(d5.join("a.rs"), "pub fn alpha() {}\npub fn beta() {}\n").unwrap();
        let d5_s = d5.to_string_lossy().to_string();
        let r5 = crate::shell::run_command("outline --max-lines 1 .", Some(&d5_s), None)
            .await
            .unwrap();
        assert_eq!(r5.exit_code, 0);
        assert!(r5.stdout.contains("pub fn alpha()"));
        assert!(!r5.stdout.contains("pub fn beta()"));
        workspace_cache::global().unwatch_root(&d5);

        // Case 6 (P1 #6): Positive glob `-g '*.rs'` must still find `.ignore`-d files on hot tree.
        let d6 = dir.join("pos_glob");
        fs::create_dir_all(&d6).unwrap();
        fs::write(d6.join(".ignore"), "skip.rs\n").unwrap();
        fs::write(d6.join("keep.rs"), "other\n").unwrap();
        fs::write(d6.join("skip.rs"), "needle\n").unwrap();
        let d6_s = d6.to_string_lossy().to_string();
        let g1 = crate::shell::run_command("rg -g '*.rs' needle .", Some(&d6_s), None)
            .await
            .unwrap();
        let _ = crate::shell::run_command("rg other .", Some(&d6_s), None)
            .await
            .unwrap();
        let g2 = crate::shell::run_command("rg -g '*.rs' needle .", Some(&d6_s), None)
            .await
            .unwrap();
        assert_eq!(g1.exit_code, 0);
        assert_eq!(g2.exit_code, 0);
        assert!(
            g2.stdout.contains("skip.rs") && g2.stdout.contains("needle"),
            "hot tree must not lose .ignore-d file under positive glob: {}",
            g2.stdout
        );
        workspace_cache::global().unwatch_root(&d6);

        // Case 7 (P1 #6 hidden variant): `rg --no-ignore -g '*.rs'` must find hidden `.skip.rs` on hot tree.
        let d7 = dir.join("pos_glob_hidden");
        fs::create_dir_all(&d7).unwrap();
        fs::write(d7.join("keep.rs"), "seed\n").unwrap();
        fs::write(d7.join(".skip.rs"), "needle\n").unwrap();
        let d7_s = d7.to_string_lossy().to_string();
        let h1 = crate::shell::run_command("rg --no-ignore -g '*.rs' needle .", Some(&d7_s), None)
            .await
            .unwrap();
        let _ = crate::shell::run_command("rg --no-ignore seed .", Some(&d7_s), None)
            .await
            .unwrap();
        let h2 = crate::shell::run_command("rg --no-ignore -g '*.rs' needle .", Some(&d7_s), None)
            .await
            .unwrap();
        assert_eq!(h1.exit_code, 0);
        assert_eq!(h2.exit_code, 0);
        assert!(
            h2.stdout.contains(".skip.rs") && h2.stdout.contains("needle"),
            "hot tree must not lose hidden file under --no-ignore + positive glob: {}",
            h2.stdout
        );
        workspace_cache::global().unwatch_root(&d7);

        // Case 8 (P2 #1 extensionless): extensionless `foo` with `fn foo() {}` suppresses `.xyz` warning.
        let d8 = dir.join("extless_generic");
        fs::create_dir_all(&d8).unwrap();
        fs::write(d8.join("foo"), "seed\nfn foo() {}\n").unwrap();
        fs::write(d8.join("test.xyz"), "plain text\n").unwrap();
        let d8_s = d8.to_string_lossy().to_string();
        let _ = crate::shell::run_command("rg seed .", Some(&d8_s), None)
            .await
            .unwrap();
        let r8 = crate::shell::run_command("outline --match needle .", Some(&d8_s), None)
            .await
            .unwrap();
        assert!(
            r8.stderr.is_empty(),
            "extensionless file with generic decl must suppress .xyz warning: {}",
            r8.stderr
        );
        workspace_cache::global().unwatch_root(&d8);

        // Case 9 (New P2 #2): `--max-lines 1 . zzz.xyz` preserves trailing explicit unsupported diag.
        let d9 = dir.join("trunc_explicit");
        fs::create_dir_all(&d9).unwrap();
        fs::write(d9.join("a.rs"), "pub fn one() {}\npub fn two() {}\n").unwrap();
        fs::write(d9.join("zzz.xyz"), "plain text only\n").unwrap();
        let d9_s = d9.to_string_lossy().to_string();
        let r9 = crate::shell::run_command("outline --max-lines 1 . zzz.xyz", Some(&d9_s), None)
            .await
            .unwrap();
        assert_eq!(r9.exit_code, 0);
        assert!(r9.stdout.contains("pub fn one()"));
        assert!(!r9.stdout.contains("pub fn two()"));
        assert!(
            r9.stderr.contains(".xyz"),
            "trailing explicit unsupported file must still warn after truncation: {}",
            r9.stderr
        );
        workspace_cache::global().unwatch_root(&d9);

        let _ = fs::remove_dir_all(&dir);
    }

include!("shared/code_tests.rs");
}
