#!/usr/bin/env python3
"""Diagnose real, memory-limited test Pods and measure Save as Tool with a local LLM."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

from e2e import free_port, gateway
from kubernetes import resource
from oom_agent import Agent, compare, save

ROOT = Path(__file__).resolve().parents[1]


@contextlib.contextmanager
def cluster(options, folder):
    namespace = "eg-oom-" + uuid.uuid4().hex[:8]
    command = ["kubectl", "--kubeconfig", str(options.kubeconfig), "-n", namespace]

    def kube(*args, body=None):
        return subprocess.run([*command, *args], check=True, input=body, text=True,
                              stdout=subprocess.PIPE, timeout=110).stdout

    def create(*items):
        kube("create", "-f", "-", body=json.dumps({"apiVersion": "v1", "kind": "List", "items": items}))

    kube("create", "namespace", namespace)
    print("Test namespace", namespace, flush=True)
    try:
        rbac = "rbac.authorization.k8s.io/v1"
        create({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": "reader"}},
               {"apiVersion": rbac, "kind": "Role", "metadata": {"name": "reader"}, "rules": [
                   {"apiGroups": [""], "resources": ["pods", "pods/log"], "verbs": ["get"]},
                   {"apiGroups": [""], "resources": ["events"], "verbs": ["list"]}]},
               {"apiVersion": rbac, "kind": "RoleBinding", "metadata": {"name": "reader"},
                "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": "reader"},
                "subjects": [{"kind": "ServiceAccount", "name": "reader", "namespace": namespace}]})
        # Give the MCP process only a short-lived, namespaced reader credential.
        cluster_info = json.loads(kube("config", "view", "--minify", "--flatten", "--raw",
                                       "-o", "jsonpath={.clusters[0].cluster}"))
        reader = folder / "reader.json"
        with open(reader, "x", opener=lambda path, flags: os.open(path, flags, 0o600)) as file:
            json.dump({"apiVersion": "v1", "kind": "Config", "current-context": "test",
                       "clusters": [{"name": "test", "cluster": cluster_info}],
                       "contexts": [{"name": "test", "context": {"cluster": "test", "user": "reader"}}],
                       "users": [{"name": "reader", "user": {
                           "token": kube("create", "token", "reader", "--duration=1h").strip()}}]}, file)
        for pod, container, limit in (("importer", "loader", 48), ("renderer", "worker", 64)):
            labels = {"app": "eg-oom"}
            workload = resource("Pod", pod, {"restartPolicy": "Never", "automountServiceAccountToken": False,
                "topologySpreadConstraints": [{"maxSkew": 1, "topologyKey": "kubernetes.io/hostname",
                    "whenUnsatisfiable": "DoNotSchedule", "labelSelector": {"matchLabels": labels}}],
                "containers": [{"name": container, "image": options.image, "imagePullPolicy": "IfNotPresent",
                    "securityContext": {"runAsNonRoot": True, "runAsUser": 65532,
                                        "allowPrivilegeEscalation": False, "capabilities": {"drop": ["ALL"]}},
                    "resources": {"requests": {"memory": "16Mi", "cpu": "20m"},
                                  "limits": {"memory": f"{limit}Mi", "cpu": "250m"}},
                    "command": ["python3", "-u", "-c",
                                "import time\ntime.sleep(3)\nblocks=[]\nfor n in range(1, 25):\n"
                                " print('allocating block', n, 'of 4 MiB', flush=True)\n"
                                " blocks.append(bytearray(4*1024*1024))\n time.sleep(0.2)"]}]})
            workload["metadata"]["labels"] = labels
            create(workload)
        for pod in ("importer", "renderer"):
            kube("wait", "--for=jsonpath={.status.phase}=Failed", "pod/" + pod, "--timeout=90s")
            obj = json.loads(kube("get", "pod", pod, "-o", "json"))
            state = obj["status"]["containerStatuses"][0]["state"]["terminated"]
            assert (state["reason"], state["exitCode"]) == ("OOMKilled", 137), state
            print(pod, obj["spec"]["nodeName"], state["reason"], state["exitCode"], flush=True)
        yield namespace, reader
    finally:
        kube("delete", "namespace", namespace, "--wait=false")


def configuration(namespace, reader, url, model):
    return {
        "description": "Read-only Kubernetes diagnostics",
        "targets": {
            "k8s": {"kind": "tool", "command": [sys.executable, str(ROOT / "examples/kubernetes_read.py"),
                    "--namespace", namespace, "--kubeconfig", str(reader)]},
            "planner": {"kind": "model", "url": url, "model": model, "timeout_ms": 90000},
        },
        "routes": [{"name": "planner", "prefix": "/v1", "target": "planner", "methods": ["POST"]}],
        "recipe_sources": ["k8s__pod_status", "k8s__container_resources", "k8s__pod_events",
                           "k8s__container_logs"],
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--kubeconfig", type=Path, required=True)
    parser.add_argument("--ollama", required=True)
    parser.add_argument("--model", default="llama3.2:latest")
    parser.add_argument("--image", default="rust:1.95-bookworm")
    parser.add_argument("--pairs", type=int, default=6)
    options = parser.parse_args()
    if options.pairs < 1:
        parser.error("--pairs must be positive")
    with tempfile.TemporaryDirectory(prefix="eg-oom-") as temp:
        folder = Path(temp)
        with cluster(options, folder) as (ns, reader):
            config = configuration(ns, reader, options.ollama, options.model)
            source = folder / "snapshot.json"
            source.write_text(json.dumps(config))
            admin, port = free_port(), free_port()
            with gateway(folder, source, admin, port, ["--enterprise"]):
                api = Agent.admin(admin, folder / "state/admin.token")
                first = Agent(api, port, "explorer", config["recipe_sources"])
                discovery = first.diagnose(ns, "importer")
                save(api, discovery)
                compare(api, port, config["recipe_sources"], ns, options.pairs)


if __name__ == "__main__":
    main()
