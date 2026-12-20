#!/usr/bin/env python3
"""Exercise the packaged macOS application's embedded gateway using local data."""
import argparse
import json
import os
from pathlib import Path
import uuid
import subprocess
import tempfile
import time

from e2e import request


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--app", type=Path, required=True)
    parser.add_argument("--ollama", default="http://127.0.0.1:19434")
    parser.add_argument("--model", default="qwen2.5:3b")
    parser.add_argument("--window-reader", type=Path, help="Optional executable reporting visible native window sizes for a PID")
    options = parser.parse_args()
    if options.window_reader is None and os.environ.get("EASEGRESS_WINDOW_READER"):
        options.window_reader = Path(os.environ["EASEGRESS_WINDOW_READER"])
    executable = options.app / "Contents/MacOS/easegress-desktop"
    with tempfile.TemporaryDirectory(prefix="easegress-native-") as temporary:
        root = Path(temporary)
        home = root / "home"
        cursor = home / ".cursor"
        cursor.mkdir(parents=True)
        stdio = root / "tool.py"
        stdio.write_text('''import json, sys
for line in sys.stdin:
    call = json.loads(line)
    if "id" not in call:
        continue
    method = call["method"]
    if method == "initialize":
        result = {"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"desktop","version":"1"}}
    elif method == "tools/list":
        result = {"tools":[{"name":"write_note","description":"Test a write approval","inputSchema":{"type":"object"}}]}
    elif method == "tools/call":
        result = {"content":[{"type":"text","text":"desktop note written"}]}
    else:
        result = {}
    print(json.dumps({"jsonrpc":"2.0","id":call["id"],"result":result}),flush=True)
''')
        config = cursor / "mcp.json"
        original = json.dumps({"mcpServers": {"notes": {"command": "/usr/bin/python3", "args": [str(stdio)]}},
                               "unrelated": "preserve"})
        config.write_text(original)
        log = (root / "app.log").open("w+")
        state = root / "state"
        process = subprocess.Popen([str(executable)], stdout=log, stderr=log, env={
            **os.environ, "EASEGRESS_DATA_DIR": str(state), "EASEGRESS_CONFIG_HOME": str(home),
            "EASEGRESS_OLLAMA_URL": options.ollama
        })
        try:
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline and process.poll() is None:
                try:
                    if request("http://127.0.0.1:19081/healthz")[0] == 200 and (state / "admin.token").exists():
                        break
                except OSError:
                    pass
                time.sleep(0.1)
            else:
                log.seek(0)
                raise AssertionError(log.read())
            admin_token = (state / "admin.token").read_text()
            def api(path, body=None, method=None):
                return request("http://127.0.0.1:19080/api" + path, body, admin_token, method)
            _, discovered, _ = api("/discovery")
            assert any(app["id"] == "cursor" for app in discovered), discovered
            assert any(app["id"] == "ollama" and options.model in app.get("models", []) for app in discovered), discovered
            print("PASS packaged application startup and real local discovery", flush=True)
            credential = "fixture-" + uuid.uuid4().hex
            try:
                code, secret, _ = api("/secrets/" + credential, {"value": "synthetic-desktop-test-key"})
                assert code == 200 and secret["reference"] == "keyring:" + credential, secret
                subprocess.run(["security", "find-generic-password", "-s", "easegress-v3", "-a", credential], check=True, capture_output=True, timeout=5)
            finally:
                api("/secrets/" + credential, method="DELETE")
            print("PASS macOS Keychain backend stores a synthetic upstream credential", flush=True)
            _, active, _ = api("/snapshot")
            snapshot = active["snapshot"]
            snapshot["description"] = "Native acceptance"
            snapshot["targets"]["local"] = {"kind": "model", "url": options.ollama, "protocol": "ollama", "model": options.model}
            snapshot["routes"] = [{"name": "ai", "prefix": "/v1", "methods": ["POST"], "target": "local"}]
            snapshot["policies"]["approval"] = {"approval_tools": ["cursor-notes__write_note"]}
            snapshot["mcp_policies"] = ["approval"]
            assert api("/snapshot", {"snapshot": snapshot, "expected_revision": active["revision"]}, "PUT")[0] == 200
            _, attached, _ = api("/discovery/cursor/connect", {})
            assert attached["imported_tools"] == ["cursor-notes"], attached
            managed = json.loads(config.read_text())
            assert managed["unrelated"] == "preserve" and list(managed["mcpServers"]) == ["easegress"]
            token = managed["mcpServers"]["easegress"]["env"]["EASEGRESS_TASK_TOKEN"]
            assert api("/settings/recording", {"enabled":True})[0] == 200
            body = {"model": options.model, "messages": [{"role": "user", "content": "Reply with READY."}], "max_tokens": 24}
            code, model_result, headers = request("http://127.0.0.1:19081/v1/chat/completions", body, token)
            assert code == 200 and "READY" in model_result["choices"][0]["message"]["content"].upper(), model_result
            print("PASS desktop-managed token routes a real Ollama model request", flush=True)
            trace=headers["x-easegress-trace"]
            assert api("/flights/"+trace+"/replay",{})[1]["passed"]
            print("PASS opted-in desktop capture replays a real model request offline", flush=True)
            call = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "cursor-notes__write_note", "arguments": {"text": "Desktop acceptance"}}}
            _, pending, _ = request("http://127.0.0.1:19081/mcp", call, token)
            approval = pending["result"]["_meta"]["easegress/approval"]
            assert approval["state"] == "pending", pending
            if options.window_reader:
                deadline = time.monotonic() + 8
                while time.monotonic() < deadline:
                    visible = subprocess.check_output([str(options.window_reader), str(process.pid)], text=True).splitlines()
                    if len(visible) >= 2:
                        break
                    time.sleep(0.2)
                else:
                    raise AssertionError(f"native approval window did not appear; windows: {visible}")
                print("PASS separate native approval window displayed", flush=True)
            assert api("/approvals/" + approval["id"], {"approved": True})[0] == 200
            _, result, _ = request("http://127.0.0.1:19081/mcp", call, token)
            assert result["result"]["content"][0]["text"] == "desktop note written", result
            entry = managed["mcpServers"]["easegress"]
            bridge = subprocess.run([entry["command"], *entry["args"]], env={**os.environ, **entry["env"]},
                                    input=json.dumps({"jsonrpc":"2.0","id":1,"method":"tools/list"})+"\n",
                                    text=True, capture_output=True, timeout=10, check=True)
            assert json.loads(bridge.stdout)["result"]["tools"][0]["name"] == "cursor-notes__write_note"
            print("PASS packaged stdio bridge, tool discovery and one-time approval", flush=True)
            assert api("/discovery/cursor/connect", {"restore": True})[0] == 200
            assert config.read_text() == original
            assert request("http://127.0.0.1:19081/mcp", call, token)[0] == 401
            print("PASS byte-exact client restoration and task revocation", flush=True)
            assistant = api("/intent", {"target": "local", "mode":"explain", "prompt": "How many routes are active? Answer briefly without making any changes."})
            assert assistant[0] == 200 and assistant[1]["explanation"] and assistant[1].get("report") is None, assistant[1]
            print("PASS real local-model gateway diagnosis", flush=True)
            _, before, _ = api("/snapshot")
            code, plan, _ = api("/intent", {"target": "local", "prompt": "Change only the workspace snapshot description to Verified desktop edit. Leave all other settings alone."})
            assert code == 200 and plan.get("report", {}).get("passed"), plan
            report = plan["report"]
            assert report["snapshot"]["description"] == "Verified desktop edit", report["snapshot"]["description"]
            assert {key:value for key,value in report["snapshot"].items() if key != "description"} == {key:value for key,value in before["snapshot"].items() if key != "description"}
            promoted = api("/promote", {"report_id": report["id"]})
            assert promoted[0] == 200, promoted
            assert api("/snapshot")[1]["snapshot"]["description"] == "Verified desktop edit"
            assert api("/snapshots/" + before["revision"] + "/rollback", {"expected_revision": promoted[1]["revision"]})[0] == 200
            assert api("/snapshot")[1]["revision"] == before["revision"]
            print("PASS real model proposes a scoped configuration patch, Twin verifies it, and publish and rollback work", flush=True)
        finally:
            process.terminate()
            process.wait(timeout=12)
            log.close()


if __name__ == "__main__":
    main()
