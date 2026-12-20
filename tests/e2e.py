#!/usr/bin/env python3
"""Exercise the packaged CLI against real loopback HTTP/SSE/MCP servers.

All ports, files, credentials, and processes belong to this test.
"""
import concurrent.futures
import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
EG = ROOT / "target/debug/eg"
SECRET = "easegress-fixture-secret-only"
CALLS = []
TRACES = []


class Fixture(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def reply(self, value, status=200):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/traces":
            self.reply(TRACES[-100:])
        else:
            self.reply({"path": self.path})


    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or "{}")
        CALLS.append((self.path, dict(self.headers), body))
        if self.path == "/v1/traces":
            TRACES.append(body)
            self.reply({"partialSuccess": {}})
            return
        if self.path.endswith("/embeddings"):
            self.reply({"data": [{"embedding": [1.0, 0.0, 0.0]}], "usage": {"prompt_tokens": 1}})
            return
        if (body.get("messages") or [{}])[0].get("content") == "cache acceptance":
            self.reply({"choices": [{"message": {"role": "assistant", "content": "cached text"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 3, "completion_tokens": 2}})
            return
        if self.path == "/mcp":
            method = body.get("method")
            if method == "notifications/initialized":
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                return
            results = {
                "initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fixture", "version": "1"}},
                "tools/list": {"tools": [{"name": name, "description": name, "inputSchema": {"type": "object"}} for name in ("read", "send", "delete")]},
                "tools/call": {"content": [{"type": "text", "text": "executed " + body.get("params", {}).get("name", "")}]},
            }
            self.reply({"jsonrpc": "2.0", "id": body.get("id"), "result": results.get(method, {})})
            return
        if self.path.startswith("/failure"):
            self.reply({"error": "fixture unavailable"}, 503)
            return
        if body.get("stream"):
            events = [
                {"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "read", "arguments": "{\"a\":"}}]}}]},
                {"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}, "finish_reason": "tool_calls"}]},
                {"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 3}},
            ]
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                for event in events:
                    self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
                    self.wfile.flush()
                    time.sleep(0.16)
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                pass
            self.close_connection = True
            return
        self.reply({"choices": [{"message": {"role": "assistant", "content": "ok", "tool_calls": [{"id": "call_1", "function": {"name": "read", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 7, "completion_tokens": 3}, "received": body, "credential_echo": SECRET})


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def request(url, body=None, token=None, method=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    req = urllib.request.Request(url, data=None if body is None else json.dumps(body).encode(), headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as response:
            text = response.read().decode()
            return response.status, json.loads(text) if text else None, dict(response.headers)
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read()), dict(error.headers)


@contextlib.contextmanager
def gateway(directory, config, admin_port, gateway_port, extra=(), environment=None):
    logfile = open(directory / "server.log", "a")
    process = subprocess.Popen([str(EG), "up", "--config", str(config), "--data-dir", str(directory / "state"), "--admin", f"127.0.0.1:{admin_port}", "--listen", f"127.0.0.1:{gateway_port}", "--capture-bodies", *extra], env={**os.environ, "EG_FIXTURE_SECRET": SECRET, **(environment or {})}, stdout=logfile, stderr=logfile)
    try:
        for _ in range(200):
            if process.poll() is not None:
                raise AssertionError((directory / "server.log").read_text())
            try:
                urllib.request.urlopen(f"http://127.0.0.1:{gateway_port}/healthz", timeout=0.1).close()
                break
            except (OSError, urllib.error.URLError):
                time.sleep(0.05)
        else:
            raise AssertionError("gateway failed to become ready")
        yield
    finally:
        process.send_signal(signal.SIGINT)
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        logfile.close()


def main():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    upstream = f"http://127.0.0.1:{server.server_port}"
    admin_port, gateway_port = free_port(), free_port()
    admin, proxy = f"http://127.0.0.1:{admin_port}", f"http://127.0.0.1:{gateway_port}"
    passed = []

    def check(name, condition):
        assert condition, name
        passed.append(name)
        print("PASS", name, flush=True)

    try:
        with tempfile.TemporaryDirectory(prefix="easegress-v3-e2e-") as temporary:
            directory = Path(temporary)
            config = directory / "snapshot.json"
            snapshot = {
                "schema": 1,
                "targets": {
                    "model": {"kind": "model", "url": upstream, "credential": "env:EG_FIXTURE_SECRET", "model": "fixture", "input_microusd_per_token": 1, "output_microusd_per_token": 2},
                    "tools": {"kind": "tool", "url": upstream + "/mcp"},
                },
                "mcp_policies": ["tools"],
                "policies": {"identity": {"allow": "request.identity == 'alice'", "max_output_tokens": 32}, "tools": {"approval_tools": ["tools__send"], "denied_tools": ["tools__delete"]}},
                "routes": [{"name": "ai", "prefix": "/v1", "methods": ["POST"], "target": "model", "policies": ["identity"]}],
            }
            config.write_text(json.dumps(snapshot))
            with gateway(directory, config, admin_port, gateway_port):
                admin_token = (directory / "state/admin.token").read_text()

                def api(path, body=None, method=None):
                    return request(admin + "/api" + path, body, admin_token, method)

                status, _, _ = request(admin + "/api/status")
                check("admin authentication", status == 401)
                task_body = {"identity": "alice", "name": "fixture", "expires_in_seconds": 300, "budget_microusd": 100000, "routes": ["ai"]}
                status, issued, _ = api("/tasks", task_body)
                token = issued["token"]
                check("scoped credential issuance", status == 200 and SECRET not in token)
                body = {"model": "requested", "messages": [{"role": "user", "content": "hello"}]}
                status, result, headers = request(proxy + "/v1/chat/completions", body, token)
                check("real model proxy and credential injection", status == 200 and result["received"]["model"] == "fixture" and any(call[1].get("authorization") == "Bearer " + SECRET for call in CALLS))
                check("upstream credential removed from output", SECRET not in json.dumps(result))
                check("tool-call JSON preserved", result["choices"][0]["finish_reason"] == "tool_calls")
                trace = headers.get("x-easegress-trace")
                status, flight, _ = api("/flights/" + trace)
                check("durable usage and decisions", status == 200 and flight["cost_microusd"] == 13 and flight["decisions"] and SECRET not in json.dumps(flight))
                started = time.monotonic()
                req = urllib.request.Request(proxy + "/v1/chat/completions", data=json.dumps({**body, "stream": True}).encode(), headers={"Content-Type": "application/json", "Authorization": "Bearer " + token})
                with urllib.request.urlopen(req, timeout=10) as response:
                    first = response.readline()
                    first_at = time.monotonic() - started
                    remaining = response.read()
                check("SSE arrives before upstream completion", first_at < 0.30 and b"tool_calls" in first)
                check("fragmented streaming tools and usage preserved", b'1}' in remaining and b'[DONE]' in remaining and b'usage' in remaining)
                status, twin, _ = api("/twin", {"snapshot": snapshot, "cases": [{"method": "POST", "path": "/v1/chat/completions", "identity": "alice", "body": body, "expect": "allow"}, {"method": "POST", "path": "/v1/chat/completions", "identity": "mallory", "body": body, "expect": "deny"}]})
                check("isolated twin with adversarial identity", status == 200 and twin["passed"])
                event = "data: " + json.dumps({
                    "choices": [{
                        "delta": {"tool_calls": [{"index": 0, "id": "call_fixture",
                                                "function": {"name": "read", "arguments": '{"a":1}'}}]},
                        "finish_reason": "tool_calls"
                    }]
                }) + "\n\n"
                split = len(event) // 2
                streaming_case = {
                    "name": "Anthropic client receives fragmented model tool call",
                    "method": "POST", "path": "/v1/messages", "identity": "alice",
                    "body": {**body, "stream": True}, "expect": "allow", "expect_output": "input_json_delta",
                    "upstream_frames": [event[:split], event[split:], "data: [DONE]\n\n"]
                }
                # JSON fragments are split at transport boundaries, not SSE event boundaries.
                _, wire_report, _ = api("/twin", {"snapshot": snapshot, "cases": [streaming_case]})
                check("Twin replays fragmented tool frames through the real adapter", wire_report["passed"])
                broken = {**streaming_case, "upstream_frames": streaming_case["upstream_frames"][:1]}
                _, broken_report, _ = api("/twin", {"snapshot": snapshot, "cases": [broken]})
                check("Twin rejects an incomplete model stream", not broken_report["passed"])

                before_calls = len(CALLS)
                api("/flights/" + trace + "/replay", {})
                check("replay causes no upstream side effects", before_calls == len(CALLS))
                invalid = {**snapshot, "routes": [{"name": "bad", "prefix": "/", "target": "missing"}]}
                status, _, _ = api("/twin", {"snapshot": invalid})
                check("invalid candidate rejected", status == 400)
                _, current, _ = api("/snapshot")
                changed = json.loads(json.dumps(snapshot))
                changed["description"] = "revision one"
                status, _, _ = api("/snapshot", {"snapshot": changed, "expected_revision": current["revision"]}, "PUT")
                check("atomic snapshot activation", status == 200)
                _, current_plugin_base, _ = api("/snapshot")
                component = ROOT / "examples/identity.component.wat"
                plugin = json.loads(json.dumps(changed))
                plugin["policies"]["identity"]["plugin"] = str(component)
                plugin["policies"]["identity"]["plugin_sha256"] = hashlib.sha256(component.read_bytes()).hexdigest()
                _, checked, _ = api("/twin", {"snapshot": plugin, "cases": [
                    {"method": "POST", "path": "/v1/chat/completions", "identity": "alice", "body": body, "expect": "allow"}
                ]})
                check("Twin compiles the versioned Wasmtime component", checked["passed"])
                code, activated, _ = api("/promote", {"report_id": checked["id"]})
                check("Wasm component hot-loads into the active proxy", code == 200 and request(proxy + "/v1/chat/completions", body, token)[0] == 200)
                code, _, _ = api("/snapshots/" + current_plugin_base["revision"] + "/rollback",
                                  {"expected_revision": activated["revision"]})
                check("rollback unloads the Wasm component", code == 200)

                status, _, _ = api("/promote", {"report_id": twin["id"]})
                check("stale twin cannot overwrite newer revision", status == 400)
                _, current, _ = api("/snapshot")
                budget_candidate = json.loads(json.dumps(changed))
                budget_candidate["targets"]["local"] = {"kind": "model", "url": upstream, "model": "local"}
                budget_candidate["policies"]["identity"]["budget"] = {
                    "limit_microusd": 20, "scope": "identity", "period": "month",
                    "timezone": "Asia/Shanghai", "fallback_target": "local"
                }
                budget_candidate["policies"]["identity"]["mask_and_restore"] = [r"alice@example\.test"]
                status, _, _ = api("/snapshot", {"snapshot": budget_candidate, "expected_revision": current["revision"]}, "PUT")
                check("monthly budget policy published", status == 200)
                sensitive = {**body, "messages": [{"role": "user", "content": "Contact alice@example.test"}]}
                status, protected, _ = request(proxy + "/v1/chat/completions", sensitive, token)
                check("monthly budget selects the free local target", status == 200 and protected["received"]["model"] == "local")
                check("privacy placeholder is scoped to the request", "alice@example.test" not in json.dumps(CALLS[-1][2]) and "alice@example.test" in json.dumps(protected))
                check("wallet keeps monthly identity and replacement cost", api("/budgets")[1][0]["spent_microusd"] == 0)
                _, budget_active, _ = api("/snapshot")
                assert api("/snapshot", {"snapshot": changed, "expected_revision": budget_active["revision"]}, "PUT")[0] == 200
                config.write_text("{ invalid")
                time.sleep(1.2)
                _, current, _ = api("/snapshot")
                check("invalid watched file keeps last valid snapshot", current["snapshot"]["description"] == "revision one")
                changed["description"] = "watch recovered"
                config.write_text(json.dumps(changed))
                time.sleep(1.2)
                _, current, _ = api("/snapshot")
                check("file watcher recovers after repair", current["snapshot"]["description"] == "watch recovered")
                mcp = lambda method, params={}: request(proxy + "/mcp", {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}, token)
                status, listed, _ = mcp("tools/list")
                names = [tool["name"] for tool in listed["result"]["tools"]]
                check("MCP federation filters forbidden tools", status == 200 and "tools__read" in names and "tools__delete" not in names)
                _, denied, _ = mcp("tools/call", {"name": "tools__delete", "arguments": {}})
                check("hidden tool cannot be called directly", "error" in denied)
                _, pending, _ = mcp("tools/call", {"name": "tools__send", "arguments": {"to": "fixture@example.test"}})
                approval = pending["result"]["_meta"]["easegress/approval"]
                check("privileged call waits for approval", approval["state"] == "pending")
                api("/approvals/" + approval["id"], {"approved": True})
                _, done, _ = mcp("tools/call", {"name": "tools__send", "arguments": {"to": "fixture@example.test"}})
                check("approved call executes once", done["result"]["content"][0]["text"] == "executed send")
                _, pending_again, _ = mcp("tools/call", {"name": "tools__send", "arguments": {"to": "fixture@example.test"}})
                check("one-time approval is consumed", pending_again["result"]["isError"])
                api("/approvals/" + pending_again["result"]["_meta"]["easegress/approval"]["id"],
                    {"approved": False, "permanent": True})
                _, still_denied, _ = mcp("tools/call", {"name": "tools__send", "arguments": {"to": "different@example.test"}})
                check("permanent denial applies across tool arguments", "error" in still_denied)
                _, single, _ = api("/tasks", {**task_body, "name": "concurrent", "request_limit": 1})
                with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
                    results = list(pool.map(lambda _: request(proxy + "/v1/chat/completions", body, single["token"])[0], range(8)))
                check("concurrent request allowance stays atomic", results.count(200) == 1 and results.count(402) == 7)
                api("/tasks/" + issued["task"]["id"], method="DELETE")
                check("revocation takes effect on the next request", request(proxy + "/v1/chat/completions", body, token)[0] == 401)
                records_before_restart = len(api("/flights")[1])
            with gateway(directory, config, admin_port, gateway_port):
                _, flights, _ = request(admin + "/api/flights", token=admin_token)
                check("records survive process restart", len(flights) == records_before_restart)
                check("revocations survive process restart", request(proxy + "/v1/chat/completions", body, token)[0] == 401)
                client_config = directory / "claude.json"
                original = '{"env":{"UNRELATED":"preserve"},"permissions":{"allow":[]}}'
                client_config.write_text(original)
                command = [str(EG), "connect", "claude-code", "--config", str(client_config),
                           "--admin", admin, "--gateway", proxy, "--data-dir", str(directory / "state")]
                subprocess.run(command, check=True, capture_output=True)
                connected = json.loads(client_config.read_text())
                managed_token = connected["env"]["ANTHROPIC_AUTH_TOKEN"]
                check("client connection preserves unrelated settings", connected["env"]["UNRELATED"] == "preserve" and managed_token.startswith("eg_"))
                subprocess.run(command + ["--restore"], check=True, capture_output=True)
                check("client configuration restore is lossless", client_config.read_text() == original)
                _, tasks, _ = request(admin + "/api/tasks", token=admin_token)
                check("client restore revokes its issued task", any(task["spec"]["name"] == "claude-code" and task["revoked"] for task in tasks))
    finally:
        server.shutdown()
        server.server_close()
    print(f"\n{len(passed)} end-to-end checks passed.")


if __name__ == "__main__":
    main()
