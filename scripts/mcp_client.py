"""Small stdio MCP test driver. No model, account or agent configuration needed."""
import json
import os
import select
import subprocess
import time


class Client:
    def __init__(self, binary, **kwargs):
        self.proc = subprocess.Popen([binary, "mcp"], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, bufsize=0, **kwargs)
        self.pending = b""
        self.sequence = 0
        init = self.request("initialize", {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "fastsh-port-test", "version": "1"}})
        assert init["serverInfo"]["name"] == "fastsh-mac" and "tools" in init["capabilities"], init
        self.send("notifications/initialized", {}, notify=True)

    def send(self, method, params, notify=False):
        msg = dict(jsonrpc="2.0", method=method, params=params)
        if not notify:
            self.sequence += 1
            msg["id"] = self.sequence
        data = (json.dumps(msg) + "\n").encode()
        while data:
            data = data[self.proc.stdin.write(data):]
        return msg.get("id")

    def receive(self, seconds=10):
        deadline = time.monotonic() + seconds
        while b"\n" not in self.pending:
            if not select.select([self.proc.stdout], [], [], max(0, deadline-time.monotonic()))[0]:
                raise TimeoutError("no MCP response")
            data = os.read(self.proc.stdout.fileno(), 65536)
            if not data:
                raise EOFError("MCP server closed stdout")
            self.pending += data
        line, self.pending = self.pending.split(b"\n", 1)
        return json.loads(line)

    def request(self, method, params):
        number = self.send(method, params)
        msg = self.receive()
        assert msg.get("id") == number and "result" in msg, msg
        return msg["result"]

    def tool(self, name, error=False, **arguments):
        result = self.request("tools/call", dict(name=name, arguments=arguments))
        assert bool(result.get("isError")) == error, result
        return result["content"][0]["text"]

    def close(self):
        self.proc.stdin.close()
        try:
            assert self.proc.wait(4) == 0
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
            raise
        finally:
            self.proc.stdout.close()
