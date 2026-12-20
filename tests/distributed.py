#!/usr/bin/env python3
"""Verify two real gateways share identity, budgets and approvals through Redis."""
import concurrent.futures
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import uuid

from e2e import Fixture, gateway, free_port, request


def main():
    executable = os.environ["REDIS_SERVER"]
    with tempfile.TemporaryDirectory(prefix="easegress-v3-distributed-") as temporary:
        root = Path(temporary)
        port = free_port()
        redis = subprocess.Popen([executable, "--bind", "127.0.0.1", "--port", str(port), "--save", "", "--appendonly", "no", "--logfile", str(root / "redis.log")], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        fixture = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        try:
            time.sleep(0.3)
            config = root / "snapshot.json"
            upstream = f"http://127.0.0.1:{fixture.server_port}"
            config.write_text(json.dumps({"schema": 1, "targets": {"fixture": {"kind": "model", "url": upstream, "input_microusd_per_token": 1, "output_microusd_per_token": 1}, "tools": {"kind": "tool", "url": upstream + "/mcp"}}, "mcp_policies": ["approval"], "policies": {"approval": {"approval_tools": ["tools__send"]}}, "routes": [{"name": "models", "prefix": "/v1", "methods": ["POST"], "target": "fixture"}]}))
            directories = [root / "node-a", root / "node-b"]
            for directory in directories:
                directory.mkdir()
            a_admin, a_proxy, b_admin, b_proxy = [free_port() for _ in range(4)]
            environment = {"EG_TEST_REDIS_URL": f"redis://127.0.0.1:{port}"}
            extra = ["--redis-url-env", "EG_TEST_REDIS_URL", "--namespace", uuid.uuid4().hex]
            with gateway(directories[0], config, a_admin, a_proxy, extra, environment), gateway(directories[1], config, b_admin, b_proxy, extra, environment):
                tokens = [(directory / "state/admin.token").read_text().strip() for directory in directories]
                api = lambda node, endpoint, body=None, method=None: request(f"http://127.0.0.1:{[a_admin,b_admin][node]}/api" + endpoint, body, tokens[node], method)
                _, task, _ = api(0, "/tasks", {"identity": "alice", "name": "shared", "expires_in_seconds": 300, "request_limit": 1, "budget_microusd": 100000})
                def call(index):
                    return request(f"http://127.0.0.1:{[a_proxy,b_proxy][index%2]}/v1/chat/completions", {"messages": [{"role": "user", "content": "distributed limit"}]}, task["token"])[0]
                with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
                    statuses = list(pool.map(call, range(12)))
                assert statuses.count(200) == 1 and statuses.count(402) == 11, statuses
                print("PASS cross-node authentication and atomic request allowance", flush=True)
                _, listed, _ = api(1, "/tasks")
                assert listed[0]["spent_microusd"] == 10 and listed[0]["reserved_microusd"] == 0, listed
                print("PASS cross-node budget settlement", flush=True)
                _, tool_task, _ = api(0, "/tasks", {"identity": "alice", "name": "approval", "expires_in_seconds": 300})
                payload = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "tools__send", "arguments": {}}}
                _, pending, _ = request(f"http://127.0.0.1:{a_proxy}/mcp", payload, tool_task["token"])
                approval_id = pending["result"]["_meta"]["easegress/approval"]["id"]
                assert api(1, "/approvals/" + approval_id, {"approved": True})[0] == 200
                _, result, _ = request(f"http://127.0.0.1:{b_proxy}/mcp", payload, tool_task["token"])
                assert result["result"]["content"][0]["text"] == "executed send", result
                print("PASS approval decision transfers between nodes", flush=True)
                api(0, "/tasks/" + tool_task["task"]["id"], method="DELETE")
                assert request(f"http://127.0.0.1:{b_proxy}/mcp", payload, tool_task["token"])[0] == 401
                print("PASS cross-node revocation", flush=True)
        finally:
            redis.terminate()
            redis.wait(timeout=10)
            fixture.shutdown()
            fixture.server_close()


if __name__ == "__main__":
    main()
