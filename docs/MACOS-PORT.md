# FastSh macOS port plan and audit

The starting point is [QwinkleTee/fastsh 2.0.3](https://github.com/QwinkleTee/fastsh/tree/a7e48b6962de662028d938dd613a7c57643caae6), commit `a7e48b6962de662028d938dd613a7c57643caae6`. This is an independent downstream port. Preserve upstream history, the [MIT license](../LICENSE) and Copyright (c) 2026 fastsh contributors. No upstream endorsement or transfer of Windows performance results is implied.

## Findings before implementation

* The workspace was empty. The clean upstream checkout had one AGENTS.md. Its Windows checks include locked tests, Clippy, release builds, doctor and PowerShell live MCP/PE verification. There are hundreds of inline Rust tests, including parser, output, shell, cache, integration and installer cases.
* Cargo uses Rust 2021, pinned 1.100.1, static CRT on Windows MSVC x64/ARM64. build.rs already skips non-MSVC targets. CI tests both Windows architectures. Release automation also uses Ubuntu. Neither workflow exercises macOS. Isolated Unix symlink branches in fs_ops do not form a Unix runner.
* The three rmcp tools are run, run_batch (parallel, DAG, output references and reservations), and session (background processes, pipe input, regex/port/exit waits). The Windows implementation ties deno_task_shell, built-ins and fallback to CreateProcessW, Job Objects, overlapped pipes, drive paths, NTFS/ReFS and Windows shells. The cache watches ReadDirectoryChangesW. Hashing uses CNG. Web tools rely on native TLS and WinINET proxy behavior. Metrics, UI, auto-handover and update have separate platform assumptions.
* Windows install discovers many agents, can copy the exe under LOCALAPPDATA, write shortcuts, edit TOML/JSONC/YAML and optionally add hooks/rules. These defaults are inappropriate here. In disposable homes we checked Codex's `mcp add NAME -- COMMAND ARGS` and Claude Code's `mcp add --scope user --transport stdio NAME -- COMMAND ARGS` and inspected their output files.
* Initial host was x86_64 Linux with Codex, Python and cc, without Xcode, macOS SDK, Rust, Cargo or Claude Code. Installed Rust via rustup, both Darwin standard libraries, a workspace-local Claude Code CLI and Zig for a linking experiment. Native validation needs separate macOS hosts.

## Plan

1. Keep the Windows entry point and dependencies target-specific. Share the upstream schema normalization, outline classifiers, output folding, UTF-8/fence budgets and their applicable tests.
2. Give Unix commands native /bin/sh semantics, bounded capture and process-group cleanup. Build ordered independent batches and server-local pipe sessions on that same runner. Expose only supported parameters.
3. Register the current executable for explicitly named clients. Check conflicts and perform backed-up atomic edits with no hooks, network feature or instruction changes.
4. Validate on Linux, cross-check Windows and both Darwin targets, then run native jobs on Apple Silicon and Intel with isolated configuration and a reproducible benchmark harness. Keep native and agent measurements separate.
