# FastSh for macOS

An **unofficial port** of [QwinkleTee/fastsh 2.0.3](https://github.com/QwinkleTee/fastsh/tree/a7e48b6962de662028d938dd613a7c57643caae6) for Apple Silicon and Intel. Run a shell command, inspect symbols, batch independent checks or keep a pipe-based process alive across MCP calls. The Unix version uses the Mac's `/bin/sh` and system tools.

**Experimental.** Native release builds have run on Apple Silicon and Intel GitHub-hosted Macs. See [validation, client checks and benchmarks](docs/MACOS-VALIDATION.md) for the tested revision and limitations. The [original README](README-WINDOWS.md) and [upstream measurements](BENCHMARKS.md) describe Windows. No Windows timing claim applies here.

## Build and register

Use a native terminal on your Mac. Install Xcode Command Line Tools (`xcode-select --install`) and [rustup](https://rustup.rs/) first. Rustup selects the pinned compiler. This installs in a dedicated directory without sudo or shell profile edits.

```sh
git clone https://github.com/dzxi/FastSHMac.git
cd FastSHMac
cargo install --locked --path . --root "$HOME/.local/fastsh-mac"
F="$HOME/.local/fastsh-mac/bin/fastsh"
file "$F"
"$F" doctor
"$F" run --json 'printf hello; printf diagnostic >&2'
```

Expect arm64 on Apple Silicon and x86_64 on Intel. If using Rosetta, check `uname -m` and `rustc -Vv` before building. No Developer ID signing, notarization or Gatekeeper approval is claimed. A linker may apply an ad hoc signature. Prefer a local source build. No Homebrew formula or official release.

**Security** Only connect trusted clients. Anyone who can call this server can run arbitrary commands as your account, including reading inherited environment variables and files, modifying data and using the network. Agent shell approval policies may differ from MCP permissions. There is no path sandbox. Normal filesystem permissions, symlinks and volume case sensitivity apply. The port refuses `--root` and a set `FASTSH_ROOT` to avoid silently dropping the Windows guardrail.

Quit the clients first to avoid concurrent config writes. Choose either or both. The installer registers the current executable by absolute path. Leave it in place.

```sh
"$F" install --only codex --dry-run
"$F" install --only codex
codex mcp get fastsh-mac

"$F" install --only claude-code --dry-run
"$F" install --only claude-code
claude mcp get fastsh-mac
```

The installer preserves unrelated entries, saves a private sibling `.fastsh-mac-*.bak` before each change to an existing file and prints its location. Backups may contain secrets. Repeating an identical registration does nothing. It refuses conflicting entries, malformed configs and symlinked config files. Codex uses `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`). Claude Code uses `~/.claude.json` or `$CLAUDE_CONFIG_DIR/.claude.json`. Standard TOML tables and strict JSON are supported. JSON formatting and key order may change. No hooks, tool enforcement or agent rule files are installed.

Alternatively, after making your own backups and checking for conflicts, use the clients directly:

```sh
codex mcp add fastsh-mac -- "$F" mcp
claude mcp add --scope user --transport stdio fastsh-mac -- "$F" mcp
```

Restart your client. Use `/mcp` to inspect the connection and ask it to run `printf hello` with the FastSh `run` tool. Confirm which tool it actually selected. For an offline protocol test independent of client credentials, run `python3 scripts/test_unix.py "$F"` from the source tree. With both clients on PATH, `python3 scripts/check_clients.py "$F"` also checks discovery and connectivity in temporary profiles without model calls.

## Use

```sh
"$F" run --cwd "$PWD" --timeout-ms 5000 'git status --short'
"$F" run 'outline src/unix/runner.rs | head'
"$F" run 'slice src/unix/runner.rs:1-12,20-25'
"$F" slice 'src/diff.rs#compute_diff_ops_with_mode'
"$F" batch --json 'git diff --stat' 'git status --short'
```

The CLI forwards redirected stdin for `run` unless `--no-stdin` is given. Ordinary runs preserve stdout, stderr and shell exit status for UTF-8 text within the capture limits. Signals give 128 + signal number, timeouts give 124. Batch returns 1 if any command fails. MCP transport is newline-delimited JSON-RPC over stdio via `fastsh mcp`.

| MCP tool | Example arguments |
| --- | --- |
| `run` | `{"cmd":"git status --short","cwd":".","env":{"GIT_OPTIONAL_LOCKS":"0"},"timeout_ms":5000,"compact":false}` |
| `run_batch` | `{"cmds":["pwd","git diff --stat"],"max_concurrency":2}` or `{"jobs":[{"cmd":"pwd","cwd":"src"},{"cmd":"date"}]}` |
| `session` | `{"action":"start","cmd":"cat"}`, then `{"action":"write","id":"s1","input":"hello\n","wait_ms":500}`, `{"action":"read","id":"s1"}`, `{"action":"list"}` or `{"action":"kill","id":"s1"}` |

Use the actual returned ID. Sessions live in one server process. Reads consume pending output, including any part omitted by the response budget. Use `wait_for:"@exit"` with `timeout_ms` to wait for termination (10 s default, 170 s maximum). Expiry returns the current state and leaves the process running. Release finished slots with `kill`. Writes add no newline. A stalled write closes stdin after two seconds. No PTY, terminal job control, regex waits or port polling.

## Compatibility and limits

* Each script gets a fresh shell, cwd and environment. MCP run and batch have closed stdin. Sessions retain their process and pipes. A timeout of zero or no timeout means no command deadline. A host can still cancel. The runner kills the command process group on exit, timeout or cancellation, then allows 150 ms for pipe drainage. Detached descendants outside the group can survive, as can children on abrupt server death. Use sessions for long-lived work.
* Text capture is bounded per stream. Run keeps 4 MiB, batch keeps the smaller of 1 MiB or 8 MiB divided by job count, and sessions keep 512 KiB between reads. Excess is drained and marked. Non-UTF-8 output is lossy. MCP strips ANSI, balances Markdown fences and limits text to 16,384 bytes (8,800 for batches). Set `max_output_bytes` or `FASTSH_MAX_OUTPUT_BYTES` to override, zero for no response cap. Capture limits still apply. `compact:true` folds repeated lines and test/build logs.
* Up to 16 sessions, 8 simultaneous run/batch requests, 64 jobs per batch and 32 workers per batch. Results are ordered. No DAG, fail-fast, spill handles, host handover or progress heartbeats.
* `outline` and `slice` use upstream declaration and range heuristics on explicit UTF-8 files up to 2 MiB. `compact` reads up to 4 MiB of UTF-8 stdin. Shell functions invoke these subcommands in a subprocess. Disable individual functions with `FASTSH_NO_BUILTIN=outline,slice,compact`. Other tools come from PATH. Expect BSD flags on macOS, including differences in `sed -i`, `stat` and `date`. Install `rg`, `fd` or `jq` separately if needed. No claim of GNU or Bash compatibility.
* Unix builds omit the Windows cache, web tools, updater, metrics, dashboard, hooks and multi-agent installer. No built-in network requests or proxy changes. Commands still inherit network access.

## Remove

```sh
F="$HOME/.local/fastsh-mac/bin/fastsh"
"$F" uninstall --only codex --dry-run
"$F" uninstall --only codex
"$F" uninstall --only claude-code
cargo uninstall --root "$HOME/.local/fastsh-mac" fastsh
```

Only remove the registrations you chose. If a registration has changed, inspect it before using `codex mcp remove fastsh-mac` or `claude mcp remove --scope user fastsh-mac`. Keep the binary until deregistration succeeds. Backups stay in place.

## Attribution

Copyright (c) 2026 fastsh contributors. The original [MIT license](LICENSE) applies. See [third-party notices](docs/THIRD-PARTY-NOTICES.txt) for the locked macOS dependencies. This downstream fork retains upstream history, Windows implementation, schema preparation, code classifiers, slice logic, output processing and tests. The Unix runner, session and client integration, validation and benchmark scripts are downstream work. See the [source audit and plan](docs/MACOS-PORT.md).
