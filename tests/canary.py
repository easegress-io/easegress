#!/usr/bin/env python3
"""Exercise task canaries through eg, its admin API and an upstream fault injector."""
import argparse
import concurrent.futures
import copy
import http.client
import http.server
import json
from pathlib import Path
import tempfile
import threading
import time
import urllib.request

PATH = "/v1/chat/completions"
BODY = {"messages": [{"role": "user", "content": "Reply with OK"}], "max_tokens": 8}
CANARY = "/twin/canary"


class Upstream(http.server.BaseHTTPRequestHandler):
    """Use deterministic token counts locally, or forward clean requests to Ollama."""
    ollama = None

    def log_message(self, *_):
        pass

    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        body = json.loads(raw)
        model = body["model"]
        if self.headers.get("X-Inject-Status") == "503":
            result = {"model": model, "error": "injected 503"}
            if self.headers.get("X-Report-Usage"):
                result["usage"] = {"prompt_tokens": 2, "completion_tokens": 1}
            self.send_response(503)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(result).encode())
            return
        if self.ollama:
            req = urllib.request.Request(self.ollama + self.path, data=raw,
                                         headers={"Content-Type": "application/json"})
            with urllib.request.urlopen(req, timeout=80) as upstream:
                self.send_response(upstream.status)
                self.send_header("Content-Type", upstream.headers["Content-Type"])
                self.end_headers()
                while chunk := upstream.read1(16384):
                    self.wfile.write(chunk)
            return
        self.send_response(200)
        usage = {"prompt_tokens": 7, "completion_tokens": 3}
        if body.get("stream"):
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b'data: {"choices":[{"delta":{"role":"assistant"}}]}\n\ndata: {"cho')
            time.sleep(0.05)
            self.wfile.write(b'ices":[{"delta":{"content":"OK"}}]}\n\n')
            event = {"model": model, "usage": usage}
            self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\ndata: [DONE]\n\n")
        else:
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"model": model, "usage": usage}).encode())


def snapshot(url, model):
    return {
        "targets": {"chat": {"kind": "model", "url": url, "model": model, "timeout_ms": 90000,
                             "input_microusd_per_token": 1, "output_microusd_per_token": 2}},
        "policies": {"spend": {"budget": {"limit_microusd": 200000, "scope": "task"}}},
        "routes": [{"name": "models", "prefix": "/v1", "methods": ["POST"],
                    "target": "chat", "policies": ["spend"]}],
    }


class Node:
    def __init__(self, admin, gateway, token):
        self.admin, self.gateway, self.token = admin, gateway, token

    def api(self, path, body=None, method=None, expected=200):
        from e2e import request
        code, result, _ = request(self.admin + "/api" + path, body, self.token, method)
        assert code == expected, (path, code, result.get("error") if isinstance(result, dict) else None)
        return result

    def call(self, task, model, *, fail=False, stream=False, billed=False):
        client = http.client.HTTPConnection(self.gateway, timeout=90)
        headers = {"Content-Type": "application/json", "Authorization": "Bearer " + task["token"]}
        if fail:
            headers["X-Inject-Status"] = "503"
        if billed:
            headers["X-Report-Usage"] = "true"
        try:
            client.request("POST", PATH, json.dumps({**BODY, "stream": stream}), headers)
            response = client.getresponse()
            raw = response.read()
            assert response.status == (503 if fail else 200), (response.status, raw[:250])
            if stream:
                events = [json.loads(line[5:]) for line in raw.splitlines()
                          if line.startswith(b"data:") and b"[DONE]" not in line]
                result = next(event for event in events if event.get("usage"))
            else:
                result = json.loads(raw)
            assert result["model"] == model, result
            if fail:
                assert result["error"] == "injected 503"
            trace = self.api("/flights/" + response.getheader("x-easegress-trace"))
            assert trace["task_id"] == task["task"]["id"] and trace["status"] == response.status, trace
            assert bool(trace.get("canary_id")) == (model == self.candidate), trace
            if stream:
                assert trace.get("first_token_ms") is not None, trace
            usage = result.get("usage", {})
            assert fail or usage.get("prompt_tokens", 0) > 0
            rates = (3, 5) if model == self.candidate else (1, 2)
            cost = usage.get("prompt_tokens", 0) * rates[0] + usage.get("completion_tokens", 0) * rates[1]
            assert trace["cost_microusd"] == cost, trace
            print("PASS", self.gateway, task["task"]["spec"]["name"], model, response.status,
                  usage, "cost", cost, "µUSD", flush=True)
            return cost
        finally:
            client.close()


def exercise(a, b, candidate):
    a.candidate = b.candidate = candidate
    base = a.api("/snapshot")
    assert base["revision"] == b.api("/snapshot")["revision"]
    old = base["snapshot"]["targets"]["chat"]["model"]
    assert old != candidate
    change = copy.deepcopy(base["snapshot"])
    change["targets"]["chat"].update(model=candidate, input_microusd_per_token=3,
                                     output_microusd_per_token=5)

    def issue(name):
        return a.api("/tasks", {"identity": "same-user", "name": name, "expires_in_seconds": 600,
                                "routes": ["models"], "request_limit": 50, "budget_microusd": 100000})

    def report(snapshot=change, expect="allow"):
        return a.api("/twin", {"snapshot": snapshot, "cases": [
            {"method": "POST", "path": PATH, "body": BODY, "identity": "same-user", "expect": expect}]})

    selected, control = issue("selected"), issue("control")
    selected_id = selected["task"]["id"]
    previous_cost = a.call(selected, old)
    trial = {"report_id": report()["id"], "route": "models", "task_ids": [selected_id],
             "failure_threshold": 1, "duration_seconds": 300, "approved": True}
    a.api(CANARY, {**trial, "approved": False}, expected=400)
    a.api(CANARY, {**trial, "report_id": report(expect="deny")["id"]}, expected=400)
    a.api(CANARY, {**trial, "task_ids": ["unknown"]}, expected=400)
    unrelated = copy.deepcopy(change)
    unrelated["routes"][0]["require_token"] = False
    a.api(CANARY, {**trial, "report_id": report(unrelated)["id"]}, expected=400)
    started = a.api(CANARY, trial)
    assert started["active"] and b.api(CANARY) == started
    a.api(CANARY, {**trial, "report_id": report()["id"]}, expected=400)
    cost = a.call(selected, candidate, stream=True) + b.call(selected, candidate)
    control_cost = b.call(control, old)
    assert b.call(selected, candidate, fail=True) == 0
    previous_cost += a.call(selected, old)
    previous_cost += b.call(selected, old)
    status = a.api(CANARY)
    assert not status["active"] and "503" in status["reason"], status
    assert status["completed"] == 3 and status["failures"] == 1 and status["cost_microusd"] == cost
    assert status["first_token_samples"] == 1
    assert status == b.api(CANARY) and a.api("/snapshot") == b.api("/snapshot") == base
    for node in (a, b):
        tasks = {task["id"]: task for task in node.api("/tasks")}
        budgets = {json.loads(wallet["key"])[2]: wallet for wallet in node.api("/budgets")}
        for task_id, count, paid in ((selected_id, 6, cost + previous_cost),
                                     (control["task"]["id"], 1, control_cost)):
            assert tasks[task_id]["requests"] == count
            for entry in (tasks[task_id], budgets[task_id]):
                assert entry["spent_microusd"] == paid and entry["reserved_microusd"] == 0, entry
    print("PASS both task and policy ledgers, selected", cost + previous_cost, "control", control_cost,
          "µUSD, 0 reserved, first token", status["mean_first_token_ms"], "ms", flush=True)

    def restart(**settings):
        return a.api(CANARY, {**trial, "report_id": report()["id"], **settings})

    restart(failure_threshold=2)
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as workers:
        failures = [workers.submit(node.call, selected, candidate, fail=True) for node in (a, b)]
        assert [future.result() for future in failures] == [0, 0]
    assert b.api(CANARY)["failures"] == 2 and not a.api(CANARY)["active"]
    restart()
    assert a.call(selected, candidate, fail=True, billed=True) == 11
    assert b.api(CANARY)["cost_microusd"] == 11 and not b.api(CANARY)["active"]
    after_errors = next(task for task in b.api("/tasks") if task["id"] == selected_id)
    assert after_errors["requests"] == 9 and after_errors["reserved_microusd"] == 0
    assert after_errors["spent_microusd"] == previous_cost + cost + 11
    print("PASS explicit usage on 503 settled once, zero reservations", flush=True)
    manual = restart()
    a.api(CANARY + "/" + trial["report_id"] + "/stop", {}, expected=400)
    assert not b.api(CANARY + "/" + manual["id"] + "/stop", {})["active"]
    restart(duration_seconds=1)
    time.sleep(1.1)
    assert b.api(CANARY)["reason"] == "expired"
    restart()
    b.api("/tasks/" + selected_id, method="DELETE")
    from e2e import request
    assert request("http://" + a.gateway + PATH, BODY, selected["token"])[0] == 401
    a.api(CANARY + "/" + a.api(CANARY)["id"] + "/stop", {})
    print("PASS concurrent threshold, stale stop, manual rollback, expiration and revocation", flush=True)


def local():
    from e2e import gateway, free_port
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Upstream) as server, \
            tempfile.TemporaryDirectory(prefix="eg-canary-") as folder:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        directory = Path(folder)
        config = directory / "snapshot.json"
        config.write_text(json.dumps(snapshot(f"http://127.0.0.1:{server.server_port}", "stable")))
        admin, port = free_port(), free_port()
        try:
            with gateway(directory, config, admin, port, ["--enterprise"]):
                token = (directory / "state/admin.token").read_text().strip()
                node = Node(f"http://127.0.0.1:{admin}", f"127.0.0.1:{port}", token)
                exercise(node, node, "candidate")
                job = node.api("/tasks", {"identity": "user", "name": "restart", "expires_in_seconds": 180})
                original = node.api("/snapshot")
                candidate = copy.deepcopy(original["snapshot"])
                candidate["targets"]["next"] = dict(candidate["targets"]["chat"], model="candidate",
                    input_microusd_per_token=3, output_microusd_per_token=5)
                candidate["routes"][0]["target"] = "next"
                cases = [{"path": PATH, "identity": "user", "body": BODY, "expect": "allow"}]
                report = node.api("/twin", {"snapshot": candidate, "cases": cases})
                trial = {"report_id": report["id"], "route": "models", "task_ids": [job["task"]["id"]],
                         "failure_threshold": 1, "duration_seconds": 300, "approved": True}
                node.api(CANARY, trial)
            with gateway(directory, config, admin, port, ["--enterprise"]):
                assert node.api(CANARY)["active"]
                node.call(job, "candidate")
                stale = node.api("/twin", {"snapshot": candidate, "cases": cases})
                changed = dict(original["snapshot"], description="New revision")
                report = node.api("/twin", {"snapshot": changed, "cases": cases})
                revision = node.api("/promote", {"report_id": report["id"], "approved": True})
                assert node.api(CANARY)["reason"] == "base revision changed"
                node.api(CANARY, {**trial, "report_id": stale["id"]}, expected=400)
                node.api("/snapshots/" + original["revision"] + "/rollback",
                         {"approved": True, "expected_revision": revision["revision"]})
                node.call(job, "stable")
                assert not node.api(CANARY)["active"]
                print("PASS restart, target switch, stale report and rollback without revival", flush=True)
        finally:
            server.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--serve", type=int)
    parser.add_argument("--ollama")
    args = parser.parse_args()
    if args.serve:
        Upstream.ollama = args.ollama
        http.server.ThreadingHTTPServer(("0.0.0.0", args.serve), Upstream).serve_forever()
    else:
        local()
