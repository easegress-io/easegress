#!/usr/bin/env python3
"""Run the upload suite via a fleet-managed HTTPRoute on two Kubernetes nodes."""
import argparse
import json
from pathlib import Path
import subprocess
import uuid

from kubernetes import resource, workload

ROOT = Path(__file__).resolve().parents[1]
GROUP = "gateway.networking.k8s.io/v1"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--kubeconfig", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--fixture-image", default="rust:1.95-bookworm")
    args = parser.parse_args()
    namespace = "eg-upload-" + uuid.uuid4().hex[:10]
    controller = "easegress.io/" + namespace

    def kube(*command, body=None):
        return subprocess.run(["kubectl", "--kubeconfig", args.kubeconfig, "-n", namespace, *command],
                              text=True, input=body, stdout=subprocess.PIPE, check=True, timeout=150).stdout

    def create(*objects):
        kube("create", "-f", "-", body=json.dumps({"apiVersion": "v1", "kind": "List", "items": objects}))

    kube("create", "namespace", namespace)
    print("Namespace", namespace, flush=True)
    roles = {"easegress-gateway-fleet": namespace + "-fleet",
             "easegress-gateway-data-plane": namespace + "-data"}
    try:
        rbac = (ROOT / "deployments/kubernetes/gateway-fleet-rbac.yaml").read_text()
        for role, name in roles.items():
            rbac = rbac.replace("name: " + role, "name: " + name)
        kube("create", "-f", "-", body=rbac)
        for account in roles.values():
            kube("create", "serviceaccount", account)
            kube("create", "clusterrolebinding", account, "--clusterrole=" + account,
                 "--serviceaccount=" + namespace + ":" + account)
        script = Path(__file__).with_name("uploads.py").read_text()
        receiver = workload("receiver", args.fixture_image, ["/test/uploads.py", "--serve", "8080"],
                            8080, [("uploads", "/test")], ["python3"])
        create({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "uploads"},
                "data": {"uploads.py": script}}, *receiver)
        create(resource("GatewayClass", namespace, {"controllerName": controller}, GROUP),
               resource("Gateway", "uploads", {"gatewayClassName": namespace, "listeners": [
                   {"name": "http", "protocol": "HTTP", "port": 8080}]}, GROUP),
               resource("HTTPRoute", "uploads", {"parentRefs": [{"name": "uploads"}], "rules": [{
                   "matches": [{"path": {"type": "PathPrefix", "value": "/upload"}}],
                   "backendRefs": [{"name": "receiver", "port": 8080}]}]}, GROUP))
        create({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "controller"},
                "spec": {"serviceAccountName": namespace + "-fleet", "containers": [{
                    "name": "controller", "image": args.image, "imagePullPolicy": "IfNotPresent",
                    "args": ["gateway-controller", "--controller-name", controller,
                             "--image", args.image, "--account", namespace + "-data"]}]}})
        kube("rollout", "status", "deployment/receiver", "--timeout=90s")
        kube("wait", "--for=condition=Programmed", "gateway/uploads", "--timeout=120s")
        gateway = json.loads(kube("get", "gateway/uploads", "-o", "json"))
        address = gateway["status"]["addresses"][0]["value"]
        route = json.loads(kube("get", "httproute/uploads", "-o", "json"))
        conditions = route["status"]["parents"][0]["conditions"]
        assert {"Accepted", "ResolvedRefs"} <= {c["type"] for c in conditions if c["status"] == "True"}
        pods = json.loads(kube("get", "pods", "-l", "gateway.networking.k8s.io/gateway-name=uploads",
                               "-o", "json"))["items"]
        placement = {pod["spec"]["nodeName"]: pod["status"]["containerStatuses"][0]["imageID"]
                     for pod in pods}
        print("Gateway", address, "replicas", placement, flush=True)
        assert len(placement) == 2 and len(set(placement.values())) == 1
        print(kube("exec", "deployment/receiver", "--", "python3", "/test/uploads.py",
                   "--gateway", address + ":8080"), flush=True)
    finally:
        kube("delete", "namespace", namespace, "--wait=false")
        kube("delete", "gatewayclass", namespace, "--ignore-not-found", "--wait=false")
        for kind in ("clusterrolebinding", "clusterrole"):
            kube("delete", kind, *roles.values(), "--ignore-not-found")


if __name__ == "__main__":
    main()
