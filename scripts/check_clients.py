"""Exercise installed clients in a disposable profile. No prompts or model calls."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile


def check_codex(root, env):
    # The experimental app-server API also lets us test actual tool invocation
    # without involving a model. Detect protocol changes as explicit failures.
    process = subprocess.Popen(["codex", "app-server", "--listen", "stdio://"],
                               cwd=root, env=env, text=True, stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE)
    def request(number, method, **params):
        process.stdin.write(json.dumps(dict(method=method, id=number, params=params))+"\n")
        process.stdin.flush()
        for line in process.stdout:
            message = json.loads(line)
            if message.get("id") == number:
                if "error" in message:
                    raise RuntimeError(f"{method} failed: {message['error']['message']}")
                return message["result"]
        raise EOFError("Codex app-server stopped")

    def timed_out(*_):
        raise TimeoutError("Codex app-server timed out")

    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(45)
    try:
        request(1, "initialize", clientInfo=dict(name="fastsh_test", version="1"),
                capabilities=dict(experimentalApi=True))
        process.stdin.write('{"method":"initialized"}\n')
        tid = request(2, "thread/start", ephemeral=True, cwd=str(root))["thread"]["id"]
        status = request(3, "mcpServerStatus/list", threadId=tid, serverName="fastsh-mac")
        server = next(s for s in status["data"] if s["name"] == "fastsh-mac")
        assert sorted(server["tools"]) == ["run", "run_batch", "session"]
        result = request(4, "mcpServer/tool/call", threadId=tid, server="fastsh-mac",
                         tool="run", arguments={"cmd": "printf port-test"})
        assert result["content"][0]["text"] == "[exit 0]\nport-test", result
        print("Codex discovered all three tools and invoked run")
    finally:
        signal.alarm(0)
        process.stdin.close()
        try:
            process.wait(5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        process.stdout.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=lambda s: Path(s).resolve())
    parser.add_argument("--only", choices=["codex", "claude-code"])
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="FastSh client ") as tmp:
        root = Path(tmp).resolve()
        (root/"codex").mkdir()
        env = dict(HOME=str(root), PATH=os.environ["PATH"], CODEX_HOME=str(root/"codex"),
                   CLAUDE_CONFIG_DIR=str(root/"claude"), CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1")
        def run(*cmd):
            return subprocess.check_output(cmd, text=True, cwd=root, env=env, timeout=45)
        for client in ([args.only] if args.only else ["codex", "claude-code"]):
            cli = "claude" if client == "claude-code" else client
            print(run(cli, "--version").strip())
            run(args.binary, "install", "--only", client)
            try:
                result = run(cli, "mcp", "get", "fastsh-mac")
                assert str(args.binary) in result, result
                if cli == "codex":
                    check_codex(root, env)
                else:
                    assert "Connected" in result, result
                    print("Claude Code connected to fastsh-mac")
            finally:
                run(args.binary, "uninstall", "--only", client)


if __name__ == "__main__":
    main()
