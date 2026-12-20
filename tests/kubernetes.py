#!/usr/bin/env python3
"""Exercise selected production paths on a task-owned Kubernetes namespace."""
import argparse
import concurrent.futures
import contextlib
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid

from e2e import free_port, request

ROOT = Path(__file__).resolve().parents[1]
DATA_PLANE = "app.kubernetes.io/name=easegress"


def resource(kind, name, spec, version="v1"):
    return {"apiVersion": version, "kind": kind, "metadata": {"name": name}, "spec": spec}


def workload(name, image, args, port, mounts=(), command=None):
    container = {"name": name, "image": image, "imagePullPolicy": "IfNotPresent", "args": args}
    if command:
        container["command"] = command
    labels = {"app": name}
    spec = {"containers": [container]}
    if mounts:
        spec["volumes"] = [{"name": volume, "configMap": {"name": volume}} for volume, _ in mounts]
        container["volumeMounts"] = [{"name": volume, "mountPath": path} for volume, path in mounts]
    if name == "sandbox":
        labels["easegress.io/isolated-sandbox"] = "true"
        return [{"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name, "labels": labels}, "spec": spec}]
    deployment = resource("Deployment", name, {"selector": {"matchLabels": labels},
                          "template": {"metadata": {"labels": labels}, "spec": spec}}, "apps/v1")
    service = resource("Service", name, {"selector": labels, "ports": [{"port": port, "targetPort": port}]})
    return [deployment, service]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--kubeconfig", required=True)
    parser.add_argument("--namespace")
    parser.add_argument("--distinct-nodes",action="store_true")
    parser.add_argument("--image", default="easegress:v3-acceptance")
    parser.add_argument("--fixture-image", default="rust:1.95-bookworm")
    parser.add_argument("--ollama", help="Ollama URL reachable from Kubernetes pods")
    options = parser.parse_args()
    namespace = options.namespace or f"easegress-acceptance-{uuid.uuid4().hex[:8]}"
    context = ["kubectl", "--kubeconfig", options.kubeconfig]

    def command(*args, text=None, scoped=True):
        complete = subprocess.run(context + (["-n", namespace] if scoped else []) + list(args),
                                  input=text, text=True, capture_output=True, timeout=100)
        if complete.returncode:
            raise RuntimeError(complete.stderr or complete.stdout)
        return complete.stdout

    def apply(*objects):
        return command("apply", "-f", "-", text=json.dumps({"apiVersion": "v1", "kind": "List", "items": objects}))

    @contextlib.contextmanager
    def port_forward(resource_name, container_port):
        port = free_port()
        with tempfile.TemporaryFile() as log:
            process = subprocess.Popen(context + ["-n", namespace, "port-forward", resource_name,
                                                  f"{port}:{container_port}"], stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline and process.poll() is None:
                    log.seek(0)
                    if b"Forwarding from" in log.read():
                        break
                    time.sleep(0.1)
                else:
                    log.seek(0)
                    raise RuntimeError(log.read().decode())
                yield f"http://127.0.0.1:{port}"
            finally:
                process.terminate()
                process.wait(timeout=10)

    def sandbox_request(path, body, token, target="easegress:19081", timeout=3):
        script = '''import json,sys,urllib.request,urllib.error
url,body,token,timeout=json.load(sys.stdin)
data=json.dumps(body).encode() if body is not None else None
request=urllib.request.Request(url,data,{"Authorization":"Bearer "+token,"Content-Type":"application/json"})
try:
    with urllib.request.urlopen(request,timeout=timeout) as response:
        print(json.dumps([response.status,json.loads(response.read())]))
except urllib.error.HTTPError as error:
    print(json.dumps([error.code,json.loads(error.read())]))
except (OSError,urllib.error.URLError):
    print(json.dumps([0,None]))
'''
        result = command("exec", "-i", "sandbox", "--", "python3", "-c", script,
                         text=json.dumps(["http://" + target + path, body, token, timeout]))
        return json.loads(result)

    command("create", "namespace", namespace, scoped=False)
    print(f"Namespace {namespace}", flush=True)
    command("apply", "-f", str(ROOT / "deployments/kubernetes/snapshot-crd.yaml"), scoped=False)
    command("wait", "--for=condition=established", "crd/snapshots.gateway.easegress.io",
            "--timeout=35s", scoped=False)
    apply(*workload("state", "redis:7-alpine", ["redis-server", "--save", "", "--appendonly", "no"], 6379))
    apply(*workload("vectors", "qdrant/qdrant:v1.16.3", [], 6333))
    fixture = {"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "provider-fixture"},
               "data": {"e2e.py": (ROOT / "tests/e2e.py").read_text()}}
    apply(fixture, *workload("upstream", options.fixture_image,
                             ["-c", "import http.server; from e2e import Fixture; http.server.ThreadingHTTPServer(('0.0.0.0',8080),Fixture).serve_forever()"],
                             8080, [("provider-fixture", "/fixture")], ["python3", "-B"]))
    command("set", "env", "deployment/upstream", "PYTHONPATH=/fixture")
    apply(*workload("sandbox", options.fixture_image, ["3600"], None, command=["sleep"]))
    command("create", "secret", "generic", "easegress-redis", "--from-literal=url=redis://state:6379")
    snapshot = {
        "schema": 1,
        "description": "Enterprise acceptance",
        "targets": {"model": {"kind": "model", "url": "http://upstream:8080", "model": "fixture",
                              "input_microusd_per_token": 1, "output_microusd_per_token": 2},
                    "embedding": {"kind": "model", "url": "http://upstream:8080"},
                    "tools": {"kind": "tool", "url": "http://upstream:8080/mcp"},
                    "service": {"kind": "service", "url": "http://upstream:8080"}},
        "policies": {
            "tools": {"approval_tools": ["tools__send"], "denied_tools": ["tools__delete"]},
            "cache": {"semantic_cache": {"embedding_target":"embedding", "qdrant_url":"http://vectors:6333",
                                          "collection":"acceptance", "threshold":0.99, "ttl_seconds":300}},
        },
        "mcp_policies": ["tools"],
        "routes": [{"name": "api", "prefix": "/api", "methods": ["GET"], "target": "service"},
                   {"name": "model", "prefix": "/v1/chat", "methods": ["POST"], "target": "model"},
                   {"name": "cache", "prefix": "/cache", "methods": ["POST"], "target": "model", "policies": ["cache"],
                    "strip_prefix": True}],
    }
    if options.ollama:
        snapshot["targets"]["local-model"]={"kind":"model","url":options.ollama,"protocol":"ollama","model":"qwen2.5:3b"}
        snapshot["routes"].append({"name":"local-model","prefix":"/live","methods":["POST"],"target":"local-model"})
    active = resource("Snapshot", "active", {"snapshot": snapshot}, "gateway.easegress.io/v1alpha1")
    apply(active)
    manifest = (ROOT / "deployments/kubernetes/gateway.yaml").read_text()
    manifest = manifest.replace("image: easegress:v3-acceptance", f"image: {options.image}").replace(
        "            - --redis-url-env", "            - --otlp-endpoint\n            - http://upstream:8080/v1/traces\n            - --redis-url-env")
    command("apply", "-f", "-", text=manifest)
    for name in ("state", "vectors", "upstream", "easegress"):
        command("rollout", "status", f"deployment/{name}", "--timeout=90s")
    command("wait", "pod/sandbox", "--for=condition=Ready", "--timeout=60s")
    command("apply", "-f", str(ROOT / "deployments/kubernetes/sandbox-network-policy.yaml"))
    def ready_pods():
        return [item["metadata"]["name"] for item in json.loads(
            command("get", "pods", "-l", DATA_PLANE, "-o", "json"))["items"]
            if not item["metadata"].get("deletionTimestamp")
            and any(condition["type"] == "Ready" and condition["status"] == "True"
                    for condition in item["status"].get("conditions", []))]

    pod_names = ready_pods()
    assert len(pod_names) == 2, pod_names
    if options.distinct_nodes:
        placement = {name: json.loads(command("get","pod",name,"-o","json"))["spec"]["nodeName"] for name in pod_names}
        assert len(set(placement.values())) == 2, placement
        print("PASS gateway replicas run on distinct Kubernetes nodes", flush=True)


    @contextlib.contextmanager
    def admin(pod):
        token = command("exec", pod, "--", "cat", "/runtime/state/admin.token").strip()
        with port_forward("pod/" + pod, 19080) as url:
            yield lambda path, body=None, method=None: request(url + "/api" + path, body, token, method)

    def revision_on_pods(expected=None, description=None):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            revisions = []
            for pod in pod_names:
                with admin(pod) as api:
                    _, state, _ = api("/snapshot")
                    revisions.append((state["revision"], state["snapshot"]["description"]))
            if all((expected is None or rev == expected) and (description is None or text == description)
                   for rev, text in revisions) and len(set(revisions)) == 1:
                return revisions[0][0]
            time.sleep(1)
        raise AssertionError(revisions)

    initial = revision_on_pods(description=snapshot["description"])
    print("PASS projected RBAC snapshot and two ready Kubernetes replicas", flush=True)
    with admin(pod_names[0]) as a, admin(pod_names[1]) as b:
        _, issued, _ = a("/tasks", {"identity": "sandbox-user", "name": "isolated job",
                                  "expires_in_seconds": 600, "budget_microusd": 100000})
        token = issued["token"]
        model_input = {"messages": [{"role": "user", "content": "Kubernetes acceptance"}], "max_tokens": 32}
        assert sandbox_request("/api", None, token)[0] == 200
        assert sandbox_request("/v1/chat/completions", model_input, token)[0] == 200
        assert sandbox_request("/api", None, token, "upstream:8080")[0] == 0
        assert b("/tasks")[1][0]["spent_microusd"] == 13
        print("PASS sandbox egress isolation and shared usage ledger", flush=True)
        if options.ollama:
            live_body={"messages":[{"role":"user","content":"Reply with READY."}],"max_tokens":24}
            status,real_model=sandbox_request("/live/v1/chat/completions",live_body,token,timeout=20)
            assert status==200 and "READY" in real_model["choices"][0]["message"]["content"].upper(), real_model
            print("PASS isolated sandbox uses real Ollama through Kubernetes", flush=True)
        rpc = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "tools__send", "arguments": {}}}
        with port_forward("pod/" + pod_names[0], 19081) as first, port_forward("pod/" + pod_names[1], 19081) as second:
            _, pending, _ = request(first + "/mcp", rpc, token)
            approval = pending["result"]["_meta"]["easegress/approval"]["id"]
            assert b("/approvals/" + approval, {"approved": True})[0] == 200
            _, completed, _ = request(second + "/mcp", rpc, token)
            assert completed.get("result", {}).get("content", [{}])[0].get("text") == "executed send", completed
        print("PASS approval on one replica executes once on the other", flush=True)
        _, cache_task, _ = a("/tasks", {"identity": "cache-user", "name": "cache client", "expires_in_seconds": 600})
        _, other_task, _ = a("/tasks", {"identity": "other-user", "name": "other client", "expires_in_seconds": 600})
        cache_body = {"messages":[{"role":"user","content":"cache acceptance"}],"max_tokens":32}
        with port_forward("pod/" + pod_names[0], 19081) as first, port_forward("pod/" + pod_names[1], 19081) as second:
            path = "/cache/v1/chat/completions"
            assert request(first + path, cache_body, cache_task["token"])[0] == 200
            _, response, headers = request(second + path, cache_body, cache_task["token"])
            assert headers.get("x-easegress-cache") == "hit", response
            code, _, headers = request(second + path, cache_body, other_task["token"])
            assert code == 200 and "x-easegress-cache" not in headers
        print("PASS real Qdrant hit on a second replica and identity isolation", flush=True)
        with port_forward("service/upstream", 8080) as collector:
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                traces = request(collector + "/traces")[1]
                if "easegress.identity" in json.dumps(traces) and "sandbox-user" in json.dumps(traces):
                    break
                time.sleep(0.25)
            else:
                raise AssertionError("no identity in received OTLP traces")
        print("PASS OTLP trace export received over Kubernetes service networking", flush=True)

        candidate = {**snapshot, "description": "Approved candidate"}
        candidate["policies"] = {**snapshot["policies"], "members": {"allow": "request.identity == 'sandbox-user'"}}
        candidate["routes"] = [{**snapshot["routes"][0], "policies": ["members"]}, *snapshot["routes"][1:]]
        cases = [{"name": "member", "method": "GET", "path": "/api", "identity": "sandbox-user", "expect": "allow"},
                 {"name": "guest", "method": "GET", "path": "/api", "identity": "guest", "expect": "deny"}]
        _, report, _ = a("/twin", {"snapshot": candidate, "cases": cases})
        assert report["passed"], report
        assert a("/promote", {"report_id": report["id"]})[0] == 400
        assert a("/promote", {"report_id": report["id"], "approved": True})[0] == 200
    active["spec"]["snapshot"] = candidate
    apply(active)
    revision_on_pods(expected=report["candidate_revision"])
    assert sandbox_request("/api", None, token)[0] == 200
    print("PASS approved change converges across Kubernetes replicas", flush=True)
    invalid = {**candidate, "routes": [{**candidate["routes"][0], "target": "missing"}]}
    active["spec"]["snapshot"] = invalid
    apply(active)
    time.sleep(3)
    revision_on_pods(expected=report["candidate_revision"])
    assert sandbox_request("/api", None, token)[0] == 200
    print("PASS invalid configuration retains last valid revision", flush=True)
    command("delete", "snapshot/active")
    time.sleep(3)
    revision_on_pods(expected=report["candidate_revision"])
    assert sandbox_request("/api", None, token)[0] == 200
    print("PASS cached configuration serves while its control-plane resource is absent", flush=True)

    active["spec"]["snapshot"] = snapshot
    apply(active)
    revision_on_pods(expected=initial)
    command("scale","deployment/easegress","--replicas=3")
    command("rollout","status","deployment/easegress","--timeout=90s")
    pod_names[:] = ready_pods()
    assert len(pod_names)==3, pod_names
    revision_on_pods(expected=initial)
    print("PASS third replica starts from the approved revision",flush=True)
    old_pods = set(pod_names)
    def rolling_traffic():
        return [sandbox_request("/api",None,token)[0] for _ in range(12)]
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
        traffic=pool.submit(rolling_traffic)
        command("rollout", "restart", "deployment/easegress")
        command("rollout", "status", "deployment/easegress", "--timeout=90s")
        statuses=traffic.result(timeout=50)
        assert all(status==200 for status in statuses), statuses
    pod_names[:] = ready_pods()
    assert not old_pods.intersection(pod_names)
    revision_on_pods(expected=initial)
    with admin(pod_names[0]) as a:
        assert next(task for task in a("/tasks")[1] if task["id"] == issued["task"]["id"])["spent_microusd"] == 13
        assert a("/tasks/" + issued["task"]["id"], method="DELETE")[0] == 200
    assert sandbox_request("/api", None, token)[0] == 401
    print("PASS rollback, rolling replacement, retained balance, and revocation", flush=True)


if __name__ == "__main__":
    main()
