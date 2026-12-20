#!/usr/bin/env python3
"""A small read-only stdio MCP server for a single Kubernetes namespace."""
import argparse
import json
import re
import subprocess
import sys

TOOLS = {
    "pod_status": ("Read termination reason, exit code and container name for a pod.", False),
    "pod_events": ("Read recent Kubernetes event reasons for a pod.", False),
    "container_resources": ("Read container requests, limits and QoS.", True),
    "container_logs": ("Read the last six log lines from a container.", True),
}


def describe(name, description, needs_container):
    fields = ["namespace", "pod"] + (["container"] if needs_container else [])
    return {"name": name, "description": description, "annotations": {"readOnlyHint": True},
            "inputSchema": {"type": "object", "required": fields, "additionalProperties": False,
                            "properties": {key: {"type": "string"} for key in fields}}}


def inspect(options, name, args):
    expected = describe(name, *TOOLS[name])["inputSchema"]["required"]
    if set(args) != set(expected) or args["namespace"] != options.namespace:
        raise ValueError("invalid scope")
    for key in expected:
        if not re.fullmatch(r"[a-z0-9][a-z0-9.-]{0,252}", args[key]):
            raise ValueError("invalid resource name")

    def kube(*command):
        return subprocess.run(["kubectl", "--kubeconfig", options.kubeconfig, "--namespace",
                               options.namespace, "--request-timeout=8s", *command],
                              check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              text=True, timeout=10).stdout

    pod = args["pod"]
    if name == "container_logs":
        logs = kube("logs", pod, "-c", args["container"], "--tail=6", "--limit-bytes=2048")
        return {"tail": logs.strip()}
    if name == "pod_events":
        events = json.loads(kube("get", "events", "--field-selector",
                                 "involvedObject.kind=Pod,involvedObject.name=" + pod, "-o", "json"))
        recent = sorted(events["items"], key=lambda item: item["metadata"]["creationTimestamp"])[-8:]
        return {"events": [{"reason": item["reason"], "type": item["type"]} for item in recent]}
    obj = json.loads(kube("get", "pod", pod, "-o", "json"))
    if name == "pod_status":
        states = obj["status"]["containerStatuses"]
        for state in states:
            end = state["state"].get("terminated") or state.get("lastState", {}).get("terminated")
            if end:
                return {"container": state["name"], "reason": end["reason"], "exitCode": end["exitCode"],
                        "restarts": state["restartCount"], "finishedAt": end["finishedAt"]}
        raise ValueError("no terminated container")
    container = next(item for item in obj["spec"]["containers"] if item["name"] == args["container"])
    resources = container.get("resources", {})
    return {"memoryLimit": resources.get("limits", {}).get("memory", "unset"),
            "memoryRequest": resources.get("requests", {}).get("memory", "unset"),
            "qos": obj["status"].get("qosClass", "unknown")}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--namespace", required=True)
    parser.add_argument("--kubeconfig", required=True)
    options = parser.parse_args()
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request:
            continue
        response = {"jsonrpc": "2.0", "id": request["id"]}
        method = request["method"]
        if method == "initialize":
            response["result"] = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                                  "serverInfo": {"name": "kubernetes-read", "version": "1.0.0"}}
        elif method == "tools/list":
            response["result"] = {"tools": [describe(name, *entry) for name, entry in TOOLS.items()]}
        elif method == "tools/call":
            try:
                params = request["params"]
                data = inspect(options, params["name"], params["arguments"])
                response["result"] = {"structuredContent": data,
                                      "content": [{"type": "text", "text": json.dumps(data)}]}
            except (KeyError, StopIteration, TypeError, ValueError, subprocess.SubprocessError):
                response["result"] = {"isError": True, "content": [
                    {"type": "text", "text": "Kubernetes read failed. Check scope and resource state."}]}
        else:
            response["error"] = {"code": -32601, "message": "Method not found"}
        print(json.dumps(response), flush=True)


if __name__ == "__main__":
    main()
