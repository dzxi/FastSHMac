"""Compare local transports on the same clean fixture plus a controlled change."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess as sp
import tempfile
import time
from mcp_client import Client


def read(*args):
    return sp.check_output(args, text=True).strip()


def metadata(binary):
    info = dict(os=platform.platform(), arch=platform.machine(), python=platform.python_version(),
                cpu_count=os.cpu_count(), git=read("git", "--version"), rustc=read("rustc", "-V"),
                cargo=read("cargo", "-V"), fastsh=read(binary, "--version"),
                revision=read("git", "rev-parse", "HEAD"), power="unknown", shell="/bin/sh")
    if platform.system() == "Darwin":
        for field in ["hw.model", "hw.memsize", "machdep.cpu.brand_string"]:
            info[field] = read("sysctl", "-n", field)
        info["os"] = read("sw_vers")
        info["power"] = read("pmset", "-g", "batt")
        info["shell_version"] = read("/bin/sh", "--version").splitlines()[0]
    else:
        info["memory_bytes"] = os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE")
        info["cpu"] = next((x.split(":", 1)[1].strip() for x in Path("/proc/cpuinfo")
                            .read_text().splitlines() if x.startswith("model name")), "unknown")
    return info


def report(samples):
    stats = {"median_ms": statistics.median(samples), "samples_ms": samples}
    if len(samples) >= 20:
        stats["p95_ms"] = sorted(samples)[math.ceil(len(samples)*.95)-1]
    return stats


def bench(args, work, pool):
    meta = metadata(args.binary)
    root = work/"fixture"
    sp.run(["git", "clone", "--quiet", "--local", "--no-hardlinks", ".", root], check=True)
    paths = sp.check_output(["git", "-C", root, "ls-files", "-z"]).decode().split("\0")[:-1]
    meta.update(files=len(paths), bytes=sum((root/p).stat().st_size for p in paths))
    with (root/"src/diff.rs").open("a") as file:
        file.write("\n// benchmark fixture\n")
    sp.run(["rustc", "--edition=2021", "--test", "src/diff.rs", "-o", "../diff-tests"],
           cwd=root, check=True)
    workloads = {
        "small_20": [f"printf '%s\\n' {i}" for i in range(20)],
        "search_inspect": ["git grep -n 'fn compute_diff_ops' -- src", "head -n 18 src/diff.rs"],
        "git": ["git status --short", "git diff -- src/diff.rs"],
        "test": ["../diff-tests --test-threads=1 >/dev/null && echo passed"],
        "batch_8": [f"head -n 2 {f}" for f in ["Cargo.toml", "LICENSE", "src/main.rs", "src/diff.rs",
                    "src/args.rs", "src/unix/code.rs", "src/unix/mod.rs", "src/unix/session.rs"]]
    }
    env = dict(os.environ, LC_ALL="C", GIT_OPTIONAL_LOCKS="0", GIT_PAGER="cat")
    start = time.perf_counter_ns()
    server = Client(args.binary, cwd=root, env=env)
    meta["mcp_init_ms"] = (time.perf_counter_ns()-start)/1e6

    def execute(argv):
        result = sp.run(argv, cwd=root, env=env, stdin=sp.DEVNULL,
                        capture_output=True, text=True, timeout=15, check=True)
        if result.stderr:
            raise ValueError(result.stderr)
        return result.stdout

    def shell(cmd):
        return execute(["/bin/sh", "-c", cmd])

    def run(mode, name):
        cmds = workloads[name]
        if name == "batch_8":
            if mode == "sh":
                return list(pool.map(shell, cmds))
            if mode == "cli":
                rows = json.loads(execute([args.binary, "batch", "--json", "--max-concurrency", "4", *cmds]))["results"]
                assert all(not r["stderr"] and not r["truncated"] and not r["exit_code"] for r in rows)
                return [r["stdout"] for r in rows]
            return server.tool("run_batch", cmds=cmds, max_concurrency=4, max_output_bytes=0)
        if mode == "sh":
            return [shell(c) for c in cmds]
        if mode == "cli":
            return [execute([args.binary, "run", "--no-stdin", c]) for c in cmds]
        return [server.tool("run", cmd=c, max_output_bytes=0) for c in cmds]

    try:
        modes = ["sh", "cli", "mcp"]
        expected = {name: run("sh", name) for name in workloads}
        wrapped = {name: ["[exit 0]\n"+s for s in outputs] for name, outputs in expected.items()}
        wrapped["batch_8"] = "".join(f"#{i+1} {s}\n" for i, s in enumerate(wrapped["batch_8"]))
        data = {mode: {name: [] for name in [*workloads, "total"]} for mode in modes}
        for i in range(-args.warmup, args.runs):
            for mode in modes[i%3:]+modes[:i%3]:
                begin = time.perf_counter_ns()
                outputs = {}
                for name in workloads:
                    t = time.perf_counter_ns()
                    outputs[name] = run(mode, name)
                    if i >= 0:
                        data[mode][name].append((time.perf_counter_ns()-t)/1e6)
                if i >= 0:
                    data[mode]["total"].append((time.perf_counter_ns()-begin)/1e6)
                for name in workloads:
                    if outputs[name] != (wrapped if mode == "mcp" else expected)[name]:
                        raise ValueError(f"output mismatch: {mode} {name}")
    finally:
        server.close()
    return dict(host=meta, warmup=args.warmup, runs=args.runs, workloads=workloads,
                correctness="matched shell, accounting for expected MCP framing",
                results={k:{n:report(v) for n,v in table.items()} for k,table in data.items()})


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=lambda s: Path(s).resolve())
    parser.add_argument("--runs", type=int, default=30)
    parser.add_argument("--warmup", type=int, default=3)
    options = parser.parse_args()
    if options.runs < 1 or options.warmup < 0:
        parser.error("runs must be positive and warmup non-negative")
    with tempfile.TemporaryDirectory() as tmp, ThreadPoolExecutor(4) as threads:
        print(json.dumps(bench(options, Path(tmp), threads), indent=2))
