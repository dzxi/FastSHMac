"""Exercise the built executable, including pipes, MCP and isolated client homes."""
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess as sp
import sys
import tempfile
import time
import unittest
from mcp_client import Client

BIN = Path(sys.argv.pop(1)).resolve()


def command(*args, code=0, **kw):
    result = sp.run([BIN, *args], capture_output=True, text=True, timeout=8, **kw)
    assert result.returncode == code, (result.returncode, result.stdout[:300], result.stderr)
    return result


def wait_for_file(path):
    for _ in range(200):
        if path.exists() and path.read_text().strip():
            return int(path.read_text())
        time.sleep(.01)
    raise AssertionError("child did not start")


def gone(pid):
    for _ in range(100):
        status = sp.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
        if not status or status.startswith("Z"):
            return
        time.sleep(.02)
    raise AssertionError(f"process {pid} still running")


class Temp(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="FastSh port 雪 ")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()


class Shell(Temp):
    def test_streams_and_environment(self):
        result = command("run", 'printf "%s" "$GREETING"; printf oops >&2; exit 7',
                         "--cwd", self.root, code=7, env=dict(os.environ, GREETING="🐚"))
        self.assertEqual((result.stdout, result.stderr), ("🐚", "oops"))
        self.assertEqual(command("run", "cat", input="pipe").stdout, "pipe")
        self.assertEqual(command("run", "cat", "--no-stdin", input="pipe").stdout, "")
        command("run", "kill -TERM $$", code=143)
        command("run", "pwd", "--cwd", self.root / "missing", code=1)

    def test_symlink_and_case(self):
        (self.root / "Source").write_text("abc\n")
        (self.root / "sub").mkdir()
        (self.root / "sub/link").symlink_to("../Source")
        self.assertIn("abc", command("run", "slice link:1-1", "--cwd", self.root / "sub").stdout)
        if not (self.root / "source").exists():
            command("run", "cat source", "--cwd", self.root, code=1)
        command("run", "pwd", env=dict(os.environ, FASTSH_ROOT=str(self.root)), code=1)
        command("mcp", "--root", self.root, code=2)

    def test_native_and_port_commands(self):
        file = self.root / "a file.rs"
        file.write_text("fn main() {\n    hello();\n}\n")
        for cmd in ["grep -n main 'a file.rs'", "head -n 2 'a file.rs' | wc -l",
                    "sed -n '2p' 'a file.rs'", "find . -name '*.rs'"]:
            self.assertEqual(command("run", cmd, cwd=self.root).stdout,
                             sp.check_output(["/bin/sh", "-c", cmd], cwd=self.root, text=True))
        self.assertIn("1: fn main()", command("run", "outline 'a file.rs'", cwd=self.root).stdout)
        self.assertIn("2:     hello();", command("run", "slice 'a file.rs#main'", cwd=self.root).stdout)
        self.assertIn("repeated", command("run", "printf 'x\\nx\\nx\\n' | compact").stdout)

    def test_pipe_pressure_and_timeout(self):
        cmd = "head -c 200000 /dev/zero >&2; head -c 200000 /dev/zero"
        out = json.loads(command("run", cmd, "--json").stdout)
        self.assertEqual((len(out["stdout"]), len(out["stderr"])), (200000, 200000))
        cmd = "sleep 30 & echo $! > pid; wait"
        out = json.loads(command("run", cmd, "--timeout-ms", "300", "--json",
                                 cwd=self.root, code=124).stdout)
        self.assertTrue(out["timed_out"])
        gone(wait_for_file(self.root / "pid"))

    def test_inherited_pipes(self):
        cmd = "sleep 30 & echo $! > pid; printf done"
        self.assertEqual(command("run", cmd, cwd=self.root).stdout, "done")
        gone(wait_for_file(self.root / "pid"))
        # Escape the group deliberately while holding both pipes.
        script = "import os,time;os.setsid();open('ready','w').close();time.sleep(3)"
        start = time.monotonic()
        cmd = f"{shlex.quote(sys.executable)} -c {shlex.quote(script)} & while [ ! -f ready ]; do sleep .01; done"
        out = json.loads(command("run", cmd, "--json", cwd=self.root).stdout)
        self.assertLess(time.monotonic()-start, 2)
        self.assertTrue(out["truncated"])

    def test_batch(self):
        result = command("batch", "--json", "sleep .1; printf first", "printf second; exit 3", code=1)
        rows = json.loads(result.stdout)["results"]
        self.assertEqual([(r["stdout"], r["exit_code"]) for r in rows], [("first", 0), ("second", 3)])


class MCP(Temp):
    def setUp(self):
        super().setUp()
        self.client = Client(BIN, cwd=self.root)
        self.addCleanup(self.client.close)
        self.tool = self.client.tool

    def test_protocol(self):
        tools = self.client.request("tools/list", {})["tools"]
        self.assertEqual(sorted(t["name"] for t in tools), ["run", "run_batch", "session"])
        for t in tools:
            self.assertTrue(t["_meta"]["anthropic/alwaysLoad"])
            self.assertNotRegex(json.dumps(t["inputSchema"]), r'anyOf|oneOf|\$ref')
        self.client.send("tools/call", {"name": "missing", "arguments": {}})
        err = self.client.receive()
        self.assertTrue("error" in err or err["result"]["isError"])
        self.assertIn("exit 9", self.tool("run", cmd="echo bad >&2; exit 9", error=True))
        self.tool("run_batch", cmds=[], error=True)
        self.tool("run", cmd="pwd", cwd="missing", error=True)

    def test_environment_and_budget(self):
        self.assertIn("🐚", self.tool("run", cmd='printf %s "$PORT_TEST"', env={"PORT_TEST": "🐚"}))
        self.assertNotIn("🐚", self.tool("run", cmd='printf %s "$PORT_TEST"'))
        s = self.tool("run", cmd="printf 'a\\na\\na\\na\\n'", compact=True)
        self.assertIn("repeated", s)
        for cap in [1, 5, 31, 128]:
            s = self.tool("run", cmd="printf '🐚%.0s' " + "x "*100, max_output_bytes=cap)
            self.assertLessEqual(len(s.encode()), cap)
            self.assertNotIn("�", s)

    def test_batch_and_concurrency(self):
        (self.root / "sub").mkdir()
        s = self.tool("run_batch", jobs=[{"cmd": "sleep .1; pwd", "cwd": "sub"},
                      {"cmd": 'printf %s "$PORT_TEST"', "env": {"PORT_TEST": "二"}}])
        self.assertLess(s.index("sub"), s.index("二"))
        self.tool("run_batch", cmds=["sleep 2", "true"], timeout_ms=100, error=True)
        ids = {self.client.send("tools/call", dict(name="run", arguments={"cmd": f"echo item{i}"})): i
               for i in range(6)}
        for _ in range(6):
            msg = self.client.receive()
            self.assertIn("item"+str(ids.pop(msg["id"])), msg["result"]["content"][0]["text"])

    def test_session(self):
        start = self.tool("session", action="start", cmd="read line; echo reply-$line; exit 4")
        sid = re.search(r"session (s\d+)", start)[1]
        self.assertIn(sid, self.tool("session", action="list"))
        out = self.tool("session", action="write", id=sid, input="abc\n", wait_for="@exit")
        self.assertIn("reply-abc", out)
        self.assertIn("exit 4", out)
        self.assertNotIn("reply-abc", self.tool("session", action="read", id=sid))
        self.tool("session", action="kill", id=sid)
        self.tool("session", action="read", id=sid, error=True)
        self.tool("session", action="start", cmd="sleep 30", wait_for="port:80", error=True)

    def test_session_cleanup(self):
        for i in range(18):
            s = self.tool("session", action="start", cmd="echo $$; exec sleep 30", wait_ms=1000)
            sid, pid = re.search(r"session (s\d+).*\n(\d+)", s).groups()
            self.tool("session", action="kill", id=sid)
            gone(int(pid))

    def test_cancellation(self):
        number = self.client.send("tools/call", dict(name="run", arguments={"cmd":"echo $$ > pid; exec sleep 30"}))
        pid = wait_for_file(self.root / "pid")
        self.client.send("notifications/cancelled", dict(requestId=number, reason="test"), notify=True)
        gone(pid)
        ping = self.client.send("ping", {})
        msg = self.client.receive()
        if msg["id"] == number:
            msg = self.client.receive()
        self.assertEqual(msg["id"], ping)

    def test_disconnect(self):
        c = Client(BIN, cwd=self.root)
        c.tool("session", action="start", cmd="echo $$ > pid; exec sleep 30")
        pid = wait_for_file(self.root / "pid")
        c.close()
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_server_signals_reap_direct_children(self):
        for sig in [signal.SIGTERM, signal.SIGINT, signal.SIGHUP]:
            c = Client(BIN, cwd=self.root)
            s = c.tool("session", action="start", cmd="echo $$; exec sleep 30", wait_ms=2000)
            pid = int(s.splitlines()[1])
            c.proc.send_signal(sig)
            self.assertEqual(c.proc.wait(4), 128+sig)
            c.proc.stdin.close()
            c.proc.stdout.close()
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)


class Installer(Temp):
    def setUp(self):
        super().setUp()
        self.env = dict(os.environ, CODEX_HOME=str(self.root/"codex"),
                        CLAUDE_CONFIG_DIR=str(self.root/"claude"), HOME=str(self.root))

    def test_client_configs(self):
        for client, path, original in [
            ("codex", self.root/"codex/config.toml",
             '# keep me\nmodel = "keep"\n[mcp_servers.other]\ncommand = "ok"\n'),
            ("claude-code", self.root/"claude/.claude.json",
             '{"mcpServers":{"other":{"command":"ok"}},"keep":123456789012345678901234}')]:
            flags = ["--only", client]
            command("install", *flags, "--dry-run", env=self.env)
            self.assertFalse(path.parent.exists())
            path.parent.mkdir()
            path.write_text(original)
            command("install", *flags, "--dry-run", env=self.env)
            self.assertEqual(path.read_text(), original)
            command("install", *flags, env=self.env)
            configured = path.read_text()
            self.assertIn("fastsh-mac", configured)
            self.assertIn(str(BIN), configured)
            self.assertIn("other", configured)
            self.assertEqual([p.read_text() for p in path.parent.glob("*.bak")], [original])
            command("install", *flags, env=self.env)
            command("uninstall", *flags, "--dry-run", env=self.env)
            self.assertEqual(configured, path.read_text())
            command("uninstall", *flags, env=self.env)
            command("uninstall", *flags, env=self.env)
            final = path.read_text()
            self.assertNotIn("fastsh-mac", final)
            if client == "codex":
                self.assertIn(original, final)
            else:
                self.assertEqual(json.loads(original), json.loads(final))
            self.assertCountEqual([p.read_text() for p in path.parent.glob("*.bak")], [original, configured])
            conflict = configured.replace(str(BIN), "/other/program")
            path.write_text(conflict)
            for action in ["install", "uninstall"]:
                command(action, *flags, env=self.env, code=1)
                self.assertEqual(path.read_text(), conflict)

    def test_invalid_config_and_symlink(self):
        path = self.root/"claude/.claude.json"
        path.parent.mkdir()
        for bad in ["", "[", '{"other":1,"other":2}', '{"mcpServers":[]}']:
            path.write_text(bad)
            command("install", "--only", "claude-code", env=self.env, code=1)
            self.assertEqual(path.read_text(), bad)
        path.unlink()
        path.symlink_to(self.root/"other")
        command("install", "--only", "claude-code", env=self.env, code=1)
        self.assertTrue(path.is_symlink())
        self.assertFalse(path.exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
