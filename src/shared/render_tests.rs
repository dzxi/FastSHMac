    #[test]
    fn strip_ansi_removes_colors_and_osc() {
        let raw = "\x1b[31merror\x1b[0m: plain \x1b]0;title\x07text\n";
        assert_eq!(strip_ansi(raw), "error: plain text\n");
    }

    #[test]
    fn fold_compact_collapses_chatter_but_keeps_errors() {
        let mut lines = Vec::new();
        for i in 0..10 {
            lines.push(format!("   Compiling crate_{i} v0.1.0"));
        }
        lines.push("error[E0308]: mismatched types".to_string());
        for _ in 0..8 {
            lines.push("test mod::ok_test ... ok".to_string());
        }
        let folded = fold_compact(&lines.join("\n"));
        assert!(folded.contains("folded 10 build/compile"));
        assert!(folded.contains("error[E0308]: mismatched types"));
        assert!(folded.contains("folded 8 passing test lines"));
    }

    #[test]
    fn fold_compact_pytest_passes_but_keeps_all_failures() {
        let mut lines = Vec::new();
        for i in 0..400 {
            lines.push(format!("PASSED tests/test_mod{}.py::test_case_{i}", i % 40));
        }
        lines.push("FAILED tests/test_mod0.py::test_case_0 - AssertionError: expected 200, got 500".to_string());
        for i in 400..800 {
            lines.push(format!("tests/test_mod{}.py::test_case_{i} PASSED [ 50%]", i % 40));
        }
        let folded = fold_compact(&lines.join("\n"));
        assert_eq!(
            folded.matches("folded 400 passing test lines").count(),
            2,
            "{folded}"
        );
        assert!(folded.contains("FAILED tests/test_mod0.py::test_case_0"), "{folded}");
        assert!(folded.len() < 800, "pytest log should fold to a few lines, got {}", folded.len());
    }

    #[test]
    fn go_test_jest_vitest_and_word_boundary_signals() {
        // go test failures
        assert_eq!(classify_signal_line("--- FAIL: TestAdd (0.01s)"), SignalLevel::Error);
        assert_eq!(classify_signal_line("FAIL\texample.com/pkg\t0.123s"), SignalLevel::Error);
        assert_eq!(classify_signal_line("FAIL"), SignalLevel::Error);
        assert!(is_structured_error_line("--- FAIL: TestAdd (0.01s)"));
        assert!(is_structured_error_line("FAIL\texample.com/pkg\t0.123s"));

        // Jest & Vitest failures
        assert_eq!(classify_signal_line("FAIL  src/auth.test.ts"), SignalLevel::Error);
        assert_eq!(classify_signal_line("● AuthService › rejects expired token"), SignalLevel::Error);
        assert_eq!(classify_signal_line("× adds numbers 2ms"), SignalLevel::Error);
        assert_eq!(classify_signal_line("✕ handles null input"), SignalLevel::Error);
        assert!(is_structured_error_line("● AuthService › rejects expired token"));
        assert!(is_structured_error_line("× adds numbers 2ms"));

        // Word-boundary false positives eliminated
        assert_eq!(classify_signal_line("INFO loaded thiserror v2.0.0"), SignalLevel::None);
        assert_eq!(classify_signal_line("DEBUG strerror(0) ok"), SignalLevel::None);
        assert_eq!(classify_signal_line("INFO error_count initialized"), SignalLevel::None);
        assert_eq!(classify_signal_line("INFO nonfatal check passed"), SignalLevel::None);
        assert_eq!(classify_signal_line("INFO hispanic locale loaded"), SignalLevel::None);

        // Real error tokens still caught
        assert_eq!(classify_signal_line("TypeError: undefined is not a function"), SignalLevel::Error);
        assert_eq!(classify_signal_line("2 errors generated."), SignalLevel::Error);
        assert_eq!(classify_signal_line("thread 'main' panicked at src/main.rs:10"), SignalLevel::Error);
    }

    #[test]
    fn truncate_head_tail_strict_closes_open_fences() {
        let mut md = String::from("# Code Sample\n\n```rust\n");
        for i in 0..80 {
            md.push_str(&format!("let var_{i:02} = {i};\n"));
        }
        md.push_str("```\n\nTrailing summary line.\n");

        for cap in [260usize, 420] {
            let capped = truncate_head_tail_strict(&md, cap, "saved to x.txt");
            assert!(capped.len() <= cap, "exceeded {cap}: {}", capped.len());
            let fence_count = capped.lines().filter(|l| l.trim() == "```" || l.trim().starts_with("```rust")).count();
            assert_eq!(fence_count % 2, 0, "unbalanced fences in {cap}B output:\n{capped}");
        }
    }

    #[test]
    fn budget_frame_and_fit_utf8_fence_safe_invariants() {
        assert_eq!(fit_utf8_fence_safe("hello", 0, CutMode::Head), "");
        assert_eq!(fit_utf8_fence_safe("hello", 0, CutMode::HeadTail), "");

        let fenced = "intro\n```rust\nlet x = \"🦀αβγ\";\nlet y = 2;\n```\n";
        for mode in [CutMode::Head, CutMode::HeadTail] {
            for cap in [4usize, 6, 10, 18, 30, 48] {
                let out = fit_utf8_fence_safe(fenced, cap, mode);
                assert!(out.len() <= cap, "mode {mode:?} cap {cap} exceeded: {}", out.len());
                let opens = out
                    .lines()
                    .filter(|l| l.trim_start().starts_with("```"))
                    .count();
                assert_eq!(opens % 2, 0, "unbalanced fence in {mode:?} {cap}B:\n{out}");
            }
        }

        let tilde_fenced = "header\n~~~~python\nprint('🦀')\nprint('ok')\n";
        for cap in [5usize, 12, 24, 64] {
            let out = fit_utf8_fence_safe(tilde_fenced, cap, CutMode::Head);
            assert!(out.len() <= cap, "tilde cap {cap} exceeded: {}", out.len());
            let opens = out
                .lines()
                .filter(|l| l.trim_start().starts_with("~~~~"))
                .count();
            assert_eq!(opens % 2, 0, "unbalanced tilde fence at {cap}B:\n{out}");
        }

        // BudgetFrame reserves header + footer before budgeting body
        let body = "```rust\n".to_string() + &"let v = 123;\n".repeat(40) + "```";
        let frame = BudgetFrame {
            header: "=== HDR ===\n",
            body: &body,
            footer: "\n[full output saved to: spill.txt]\n[5ms · built-in]",
        };
        let rendered = frame.render(140, CutMode::Head);
        assert!(rendered.len() <= 140, "frame exceeded 140B: {}", rendered.len());
        assert!(rendered.starts_with("=== HDR ==="), "header dropped:\n{rendered}");
        assert!(
            rendered.contains("[full output saved to: spill.txt]\n[5ms · built-in]"),
            "footer dropped:\n{rendered}"
        );
        let fence_cnt = rendered
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(fence_cnt % 2, 0, "unbalanced fence in frame:\n{rendered}");

        assert_eq!(truncate_cmd_header("echo   αβγδεζηθ", 8), "echo αβ…");
    }

    #[test]
    fn strip_ansi_bounds_unterminated_string_and_csi_sequences_without_corrupting_utf8() {
        // 1. Unterminated OSC/DCS/APC/PM/SOS (>4 KiB single line with multibyte UTF-8):
        //    drops only the 2-byte introducer so the UTF-8 payload survives intact.
        let utf8_body = "🦀αβγ-payload-".repeat(320);
        assert!(utf8_body.len() > MAX_ANSI_STRING_SEQ_BYTES);
        for intro in ["\x1b]", "\x1bP", "\x1b_", "\x1b^", "\x1bX"] {
            let raw = format!("pre{intro}{utf8_body}");
            let cleaned = strip_ansi(&raw);
            assert_eq!(cleaned, format!("pre{utf8_body}"), "intro={intro:?}");
            // Truncated short sequence at EOF within 4 KiB is stripped cleanly.
            assert_eq!(strip_ansi(&format!("pre{intro}short-eof")), "pre");
        }

        // 2. Runaway CSI (>256 B) and runaway intermediate escape (>256 B):
        //    drops only the 2-byte introducer; short truncated CSI at EOF is dropped.
        let runaway_csi_body = format!("{}🦀tail", "1;".repeat(160));
        assert!(runaway_csi_body.len() > MAX_CSI_SEQ_BYTES);
        assert_eq!(
            strip_ansi(&format!("A\x1b[{runaway_csi_body}")),
            format!("A{runaway_csi_body}")
        );
        assert_eq!(strip_ansi("A\x1b[31;1"), "A");

        let runaway_inter_body = format!("{}🦀end", " ".repeat(MAX_CSI_SEQ_BYTES + 24));
        assert_eq!(
            strip_ansi(&format!("B\x1b({runaway_inter_body}")),
            format!("B{runaway_inter_body}")
        );
        assert_eq!(strip_ansi("B\x1b((("), "B");

        // 3. Valid BEL-, ST-, and newline-terminated OSC/DCS/APC/PM/SOS sequences.
        assert_eq!(strip_ansi("a\x1b]0;title\x07b"), "ab");
        assert_eq!(
            strip_ansi("a\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\b"),
            "alinkb"
        );
        assert_eq!(strip_ansi("a\x1bP1$r0 m\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1b_Gi=1;AAAA\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1b^priv\x1b\\b\x1bXsos\x1b\\c"), "abc");
        assert_eq!(strip_ansi("a\x1b]0;unclosed\nb"), "a\nb");
        assert_eq!(strip_ansi("a\x1bPunclosed\nb"), "a\nb");
        assert_eq!(strip_ansi("a\x1b_unclosed\nb"), "a\nb");

        // ST starting at `scan_end - 1` still closes cleanly across the cap boundary.
        let boundary_dcs = format!("x\x1bP{}\x1b\\y", "a".repeat(MAX_ANSI_STRING_SEQ_BYTES - 1));
        assert_eq!(strip_ansi(&boundary_dcs), "xy");
    }
