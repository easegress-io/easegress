#!/usr/bin/env python3
"""Verify task-level rollback with two enterprise eg pods and real model usage."""
import argparse
import contextlib
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid

from canary import Node, exercise, snapshot
from e2e import free_port
from kubernetes import DATA_PLANE, resource, workload

ROOT = Path(__file__).resolve().parents[1]


@contextlib.contextmanager
def forward(command, pod, token):
    admin, traffic = free_port(), free_port()
    with tempfile.TemporaryFile() as logs:
        process = subprocess.Popen(command + ["port-forward", "pod/" + pod,
                                               f"{admin}:19080", f"{traffic}:19081"],
                                   stdout=logs, stderr=logs)
        try:
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline and process.poll() is None:
                logs.seek(0)
                output = logs.read()
                if b"-> 19080" in output and b"-> 19081" in output:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("Could not forward " + pod)
            print(pod, "traffic", traffic, flush=True)
            yield Node(f"http://127.0.0.1:{admin}", f"127.0.0.1:{traffic}", token)
        finally:
            process.terminate()
            process.wait(timeout=10)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--kubeconfig", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--fixture-image", default="rust:1.95-bookworm")
    parser.add_argument("--ollama", required=True, help="Base URL reachable from the fixture pod")
    parser.add_argument("--base-model", default="llama3.2:latest")
    parser.add_argument("--candidate-model", default="qwen2.5:0.5b")
    args = parser.parse_args()
    namespace = "eg-canary-" + uuid.uuid4().hex[:10]
    command = ["kubectl", "--kubeconfig", args.kubeconfig, "-n", namespace]

    def kube(*args, body=None):
        return subprocess.run(command + list(args), text=True, input=body,
                              stdout=subprocess.PIPE, check=True, timeout=140).stdout

    def create(*objects):
        kube("create", "-f", "-", body=json.dumps({"apiVersion": "v1", "kind": "List", "items": objects}))

    kube("create", "namespace", namespace)
    print("Namespace", namespace, flush=True)
    try:
        script = Path(__file__).with_name("canary.py").read_text()
        create({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "test"},
                "data": {"canary.py": script}},
               *workload("injector", args.fixture_image, ["/test/canary.py", "--serve", "8080",
                         "--ollama", args.ollama.rstrip("/")], 8080, [("test", "/test")], ["python3"]),
               *workload("state", "redis:7-alpine", ["redis-server", "--save", "", "--appendonly", "no"], 6379),
               resource("Snapshot", "active", {"snapshot": snapshot("http://injector:8080", args.base_model)},
                        "gateway.easegress.io/v1alpha1"))
        kube("create", "secret", "generic", "easegress-redis", "--from-literal=url=redis://state:6379")
        for name in ("state", "injector"):
            kube("rollout", "status", "deployment/" + name, "--timeout=90s")
        manifest = (ROOT / "deployments/kubernetes/gateway.yaml").read_text()
        kube("create", "-f", "-", body=manifest.replace("easegress:v3-acceptance", args.image))
        kube("rollout", "status", "deployment/easegress", "--timeout=120s")
        pods = json.loads(kube("get", "pods", "-l", DATA_PLANE, "-o", "json"))["items"]
        placement = {pod["spec"]["nodeName"]: pod["status"]["containerStatuses"][0]["imageID"]
                     for pod in pods}
        print("Replicas", placement, flush=True)
        assert len(pods) == len(placement) == 2 and len(set(placement.values())) == 1
        with contextlib.ExitStack() as stack:
            nodes = []
            for pod in pods:
                name = pod["metadata"]["name"]
                token = kube("exec", name, "--", "cat", "/runtime/state/admin.token").strip()
                nodes.append(stack.enter_context(forward(command, name, token)))
            exercise(*nodes, args.candidate_model)
    finally:
        kube("delete", "namespace", namespace, "--wait=false")


if __name__ == "__main__":
    main()
