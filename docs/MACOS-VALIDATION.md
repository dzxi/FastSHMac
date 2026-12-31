# Validation and measurements

## Results for FastSh 2.0.3-mac.1

Tested [d0e7c1e4847fbb81d9392ce1c694c348d43a262d](https://github.com/dzxi/FastSHMac/commit/d0e7c1e4847fbb81d9392ce1c694c348d43a262d). The linked artifacts and measurements refer to this revision. Later documentation and raw results are outside the measured checkout.

| Target | Evidence |
| --- | --- |
| [Apple Silicon, macOS 15.8.3](https://github.com/dzxi/FastSHMac/actions/runs/53056992534/job/164292563844) | Native arm64 release executable, 32 Rust tests, Clippy, doctor, 16 CLI/MCP/installer tests, client checks and benchmarks passed |
| [Intel, macOS 15.8.3](https://github.com/dzxi/FastSHMac/actions/runs/53056992534/job/164292564261) | Native x86_64 release executable, same checks and benchmarks passed |
| Linux x86_64 | 32 Rust tests, Clippy, doctor, 16 executable tests and both clients passed. Also verified a private Cargo release install, doctor, both client checks, all 16 executable tests and uninstall. A separate 500-job and 25-timeout stress check left 11 descriptors open, the same as at startup, and zero direct children |
| [Windows x64 and ARM64](https://github.com/dzxi/FastSHMac/actions/runs/53056992545) | 854 tests passed on each, one upstream timing-only test ignored on each. Clippy, release build, PE checks, doctor and live MCP verification passed |

On **both Mac runners** Codex CLI 0.180.0 discovered all three tools and invoked `run` through its app-server. Claude Code 2.1.358 connected using its user-scoped stdio entry. These tests used temporary homes without model prompts, real account settings or shell hooks. The GitHub-hosted Macs ran the matching architectures. No physical laptop, interactive approval UI, battery mode, older macOS release or Developer ID distribution was tested.

The [native workflow](https://github.com/dzxi/FastSHMac/actions/runs/53056992534) retained the following test builds for 14 days. GitHub may require sign-in. Prefer a local build once they expire. Each ZIP contains the raw benchmark JSON and a tarball with the executable, README and MIT license. See also [third-party notices](THIRD-PARTY-NOTICES.txt). Use `shasum -a 256` on the ZIP before extracting.

| Download | GitHub-reported ZIP SHA-256 |
| --- | --- |
| [Apple Silicon](https://github.com/dzxi/FastSHMac/actions/runs/53056992534/artifacts/18366703881) | `ab4d1f17e4691c9f858157441defb808534a58e74f08fbbc8c18723db42af222` |
| [Intel](https://github.com/dzxi/FastSHMac/actions/runs/53056992534/artifacts/18367976416) | `36c07ac8c7511866543ab8ea85bded342313df9f3ec6e271ff8b9889c7a25e2f` |

The unmodified upstream test build stopped with 80 Windows API errors on Linux. The Unix build runs upstream parser, diff, symbol and output regression tests. Windows-only tests remain on the Windows branch of conditional compilation. On Linux, Cargo also checked both Darwin targets including test code. A separate cross-link experiment lacked Apple's SDK and the libiconv stub. LLD linked the compiled objects against Zig 0.14.1's libSystem stub after omitting the unused iconv link flag. Those experimental binaries were never run or distributed. The Mac results above use native Cargo builds.

## Measured local workload

Times are **median / p95 in milliseconds** for each whole workload over 30 measured passes after three warm-ups. The controlled fixture was FastSh at d0e7c1e, 90 tracked files, 8,417,512 bytes before the one-line change. Both runners reported AC power, macOS 15.8.3 build 24H241, Bash 3.2.57 as /bin/sh and Rust/Cargo 1.100.1. Temperature, power mode and neighboring VM load were unavailable.

### Apple Silicon

GitHub macos-15, VirtualMac2,1, virtual Apple M1, 3 CPUs, 7 GiB RAM, Git 2.56.1 and Python 3.15.3. One MCP initialization took 3.47 ms. [Raw samples](benchmarks/d0e7c1e-arm64.json)

| Workload | Direct /bin/sh | Fresh FastSh CLI | Persistent MCP |
| --- | ---: | ---: | ---: |
| 20 small commands | 78.0 / 146.6 | 130.9 / 214.9 | 62.8 / 112.6 |
| Search and inspect | 15.2 / 21.3 | 20.5 / 32.2 | 14.0 / 20.4 |
| Git status and diff | 41.1 / 47.0 | 46.1 / 59.4 | 39.8 / 46.9 |
| Rust tests | 92.8 / 101.6 | 96.8 / 105.5 | 92.6 / 117.0 |
| Batch of 8 | 17.0 / 28.2 | 16.2 / 24.6 | 12.0 / 17.9 |
| **Full task** | 244.9 / 316.4 | 312.8 / 424.9 | 224.2 / 288.3 |

### Intel

GitHub macos-15-intel, reported Macmini6,2, Intel Core i7-8700B at 3.20 GHz, 4 CPUs, 14 GiB RAM, Git 2.55.0 and Python 3.14.7. One MCP initialization took 6.45 ms. [Raw samples](benchmarks/d0e7c1e-x86_64.json)

| Workload | Direct /bin/sh | Fresh FastSh CLI | Persistent MCP |
| --- | ---: | ---: | ---: |
| 20 small commands | 133.4 / 169.3 | 223.9 / 278.8 | 106.1 / 137.8 |
| Search and inspect | 26.4 / 33.3 | 34.9 / 53.4 | 23.7 / 33.1 |
| Git status and diff | 61.7 / 78.8 | 69.4 / 85.3 | 57.6 / 75.6 |
| Rust tests | 137.3 / 161.8 | 137.8 / 167.7 | 131.3 / 163.8 |
| Batch of 8 | 35.8 / 80.6 | 24.4 / 45.4 | 20.6 / 39.8 |
| **Full task** | 395.6 / 497.9 | 492.5 / 622.1 | 338.0 / 439.3 |

Output matched the reference after accounting for MCP headers. The persistent server had a lower full-task median on both machines. **Launching a new CLI for each command regressed full-task time** on both. The eight-job batch benefited from either FastSh path. Test-only medians were close and MCP test p95 was worse on both. Small differences are inconclusive. Each script still launches /bin/sh. The results reflect the complete driver paths, including Python process creation versus Rust process creation, and cannot establish a general shell or agent speedup.

For transparency the [first CI run](https://github.com/dzxi/FastSHMac/actions/runs/53056514297) also produced [arm64](benchmarks/cc03f31-arm64.json) and [x86_64](benchmarks/cc03f31-x86_64.json) samples before the signal cleanup change. Its checkout and runner instances differed, so the two runs are reported separately.

## Native reproduction

Run from the repository root with Xcode Command Line Tools, Git, Python 3.9+ and rustup installed. Repeat separately on Apple Silicon and Intel. Record Rosetta use if any. The [native CI workflow](../.github/workflows/macos.yml) checks the architecture, runs the same suite and collects an archive and raw timing JSON per architecture.

```sh
# Optional separate checkout to match the benchmark fixture exactly
git worktree add --detach ../fastsh-measured d0e7c1e4847fbb81d9392ce1c694c348d43a262d
cd ../fastsh-measured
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
