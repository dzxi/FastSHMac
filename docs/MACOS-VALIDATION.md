# Validation and measurements

## Status

| Target | Evidence |
| --- | --- |
| Apple Silicon macOS | Native tests and benchmark results pending |
| Intel macOS | Native tests and benchmark results pending |
| Linux x86_64 | Rust 1.100.1, 32 Rust tests and 15 executable tests passed in debug, doctor passed, Clippy clean |
| Windows x86_64 MSVC | Cross-target cargo check including tests passed from Linux. No local Windows execution |

The unmodified upstream locked test build stopped with 80 Windows API errors on Linux. The Unix build runs upstream parser, diff, symbol/range and output regression tests. Windows-only tests remain on the Windows branch of conditional compilation. On Linux, Codex CLI 0.172.0-alpha.2 recognized the installed stdio entry and Claude Code 2.1.358 reported Connected in a separate test home. These checks did not send a model prompt or modify a real profile.

## Native reproduction

Run from the repository root with Xcode Command Line Tools, Git, Python 3.9+ and rustup installed. Repeat separately on Apple Silicon and Intel. Record Rosetta use if any. The [native CI workflow](../.github/workflows/macos.yml) checks the architecture, runs the same suite and collects an archive and raw timing JSON per architecture.

```sh
sw_vers
uname -m
rustc -Vv
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
file target/release/fastsh
target/release/fastsh doctor
python3 scripts/test_unix.py target/release/fastsh
python3 scripts/bench_unix.py target/release/fastsh --warmup 3 --runs 30 > benchmark.json
```

To test installed CLIs in disposable homes without model calls, use `python3 scripts/check_clients.py target/release/fastsh` (optionally `--only codex` or `--only claude-code`). The script checks Claude Code connection status and uses the experimental Codex app-server API to list tools and invoke run. API changes can affect this check independently of stdio compatibility. CI installs pinned npm clients in a runner temporary directory.

The Python suite uses temporary homes and real pipes. It checks stdio initialization, tool discovery and errors, client cancellation, EOF, parallel jobs, ordering, process groups, escaped pipe holders, repeated session cleanup, UTF-8 budgets, shell parity, path handling and reversible config edits. To inspect the actual clients follow the README in a disposable profile. Never run a production client with an untrusted server binary.

## Local benchmark design

Run on an idle Mac, plugged in with Low Power Mode off. Record power mode and thermal conditions separately if unavailable to the script. Hosted runners are shared infrastructure and their results may be noisy. Record the JSON including model, CPU, memory, OS, architecture, power information, tool versions, git revision, number of tracked files and bytes. The fixture is a local clone of HEAD with one controlled diff. The test executable is compiled from the cloned diff module before measurement.

The driver times a complete fixed sequence for three paths, direct `/bin/sh -c`, fresh FastSh CLI and an initialized FastSh stdio server. It measures host wall time including command launch, capture and transport. One server startup is recorded separately. Each pass runs 20 tiny commands, source search and inspection, Git status and diff, the same Rust test binary and eight independent file reads. The batch uses four workers everywhere, a pre-created Python thread pool for direct shell and a single batch call for each FastSh mode. Per-command CLI invocation includes process startup. Git locks are disabled for all scenarios. No model time, login shell setup, client policies, network or token costs are included.

After an untimed shell reference, run three full warm-ups per mode and 30 measured passes, rotating order. Report workload and full-pass medians and nearest-rank p95 (only for 20+ samples). The script aborts on failure or unexpected output, comparing successful text exactly including known FastSh framing. Variable test-runner timing output is suppressed identically for every mode. No performance advantage is assumed.

## Agent comparisons are pending

For each client separately, use a test account only with authorized usage. Compare native shell against the MCP port in two fresh profiles with identical model, reasoning, permissions, environment, task and checkout. Only change the server registration and the requested tool in the prompt. Do not install hooks. Example task:

> Using [the native shell / fastsh-mac], inspect the diff algorithm, add a test for identical empty inputs, run the diff tests and summarize the patch.

Start from a fresh copy per run. Alternate mode order, do warm-ups and replay with fresh contexts. Retain tool traces to verify routing, record errors and mixed-tool runs, independently run the tests and check diffs. Time from prompt submission to final answer including model and tool latency. Report completion rate, sample counts, median and p95 when justified. Record exact prompts, models, versions, settings and any approvals. Only compare tokens or cost when both runs expose directly comparable counters. No agent or cost result has been inferred from local timings.
