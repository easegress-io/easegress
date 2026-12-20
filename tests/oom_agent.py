"""An iterative model-driven MCP client used by the Kubernetes acceptance test."""
import http.client
import json
from statistics import median
import time

from e2e import request

NAME = "diagnose_oom"
SAVED = "saved__" + NAME
DESCRIPTION = "Collect pod status, event reasons, container memory limits and log tail for OOM diagnosis."
PROMPT = ("Investigate a Kubernetes pod termination. Gather status, memory limits, events and logs. "
          "Select the next useful tool from the supplied catalog. Its named inputs will be bound "
          "from the requested namespace, pod and prior results. Use each available tool once.")


class Agent:
    @staticmethod
    def admin(port, token_file):
        token = token_file.read_text().strip()

        def api(path, body=None, method=None, expected=200):
            status, result, _ = request(f"http://127.0.0.1:{port}/api" + path, body, token, method)
            assert status == expected, (path, status, result.get("error") if isinstance(result, dict) else "")
            return result
        return api

    def __init__(self, api, port, identity, tools):
        job = api("/tasks", {"identity": identity, "name": identity, "routes": ["planner"],
                             "expires_in_seconds": 1800, "tools": tools})
        self.token = job["token"]
        self.task_id = job["task"]["id"]
        self.port = port
        self.identity = identity

    def post(self, path, payload):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=95)
        try:
            connection.request("POST", path, json.dumps(payload), {
                "Authorization": "Bearer " + self.token, "Content-Type": "application/json"})
            response = connection.getresponse()
            data = json.loads(response.read())
            assert response.status == 200 and "error" not in data, (path, response.status, data.get("error"))
            return data, response.getheader("x-easegress-trace")
        finally:
            connection.close()

    def mcp(self, method, params):
        data, trace = self.post("/mcp", {"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
        result = data["result"]
        assert not result.get("isError"), result
        return result, trace

    def infer(self, messages, fields):
        schema = {"type": "object", "properties": fields, "required": list(fields),
                  "additionalProperties": False}
        result, trace = self.post("/v1/chat/completions", {
            "messages": messages, "stream": False, "temperature": 0, "max_tokens": 180,
            "response_format": {"type": "json_schema", "json_schema": {"name": "answer", "schema": schema}},
        })
        usage = result["usage"]
        self.inference.append({"trace": trace, "model": result["model"], "input": usage["prompt_tokens"],
                               "output": usage["completion_tokens"]})
        return json.loads(result["choices"][0]["message"]["content"])

    def diagnose(self, namespace, pod, *, batch=False):
        start = time.perf_counter()
        self.inference = []
        catalog, _ = self.mcp("tools/list", {})
        available = {tool["name"]: tool for tool in catalog["tools"]}
        context = {"namespace": namespace, "pod": pod}
        prompt = PROMPT.replace("Select the next useful tool", "Choose a batch of useful tools") if batch else PROMPT
        messages = [{"role": "system", "content": prompt},
                    {"role": "user", "content": f"Investigate pod {pod} in namespace {namespace}."}]
        evidence, calls = {}, []
        while available:
            choices = {name: tool for name, tool in available.items()
                       if set(tool["inputSchema"]["required"]).issubset(context)}
            assert choices, ("unbound tool inputs", list(available))
            action = {"type": "string", "enum": list(choices)}
            if batch:
                fields = {"tools": {"type": "array", "items": action, "minItems": 1, "maxItems": len(choices)}}
                instruction = "Choose all currently available independent tools in one batch."
            else:
                fields = {"tool": action}
                instruction = "Choose one tool."
            next_step = self.infer(messages + [{"role": "user", "content":
                instruction + " Available tools: " + json.dumps(list(choices.values()), separators=(",", ":"))}],
                fields)
            selected = list(dict.fromkeys(next_step["tools"])) if batch else [next_step["tool"]]
            assert selected and set(selected) <= set(choices), next_step
            messages.append({"role": "assistant", "content": json.dumps(next_step)})
            for name in selected:
                tool = available.pop(name)
                arguments = {key: context[key] for key in tool["inputSchema"]["required"]}
                output, trace = self.mcp("tools/call", {"name": name, "arguments": arguments})
                calls.append({"name": name, "trace": trace})
                data = output["structuredContent"]
                observations = data["results"] if name == SAVED else [{"tool": name, "data": data}]
                for item in observations:
                    evidence[item["tool"]] = item["data"]
                    context.update(item["data"])
                messages.append({"role": "user", "content": json.dumps(data, separators=(",", ":"))})
        # Give every run identical evidence for the final diagnosis, independent of call order.
        diagnosis = [{"role": "user", "content":
            f"Investigate pod {pod} in namespace {namespace}. Report the exact Kubernetes termination "
            "reason, exit code, container name and memory limit. Explain the cause in one sentence "
            "using the log tail. Evidence: " + json.dumps(evidence, sort_keys=True, separators=(",", ":"))}]
        answer = self.infer(diagnosis, {"reason": {"type": "string"}, "exitCode": {"type": "integer"},
            "container": {"type": "string"}, "memoryLimit": {"type": "string"}, "diagnosis": {"type": "string"}})
        elapsed = time.perf_counter() - start
        assert len(evidence) == 4 and evidence["k8s__pod_events"]["events"]
        assert "allocating block" in evidence["k8s__container_logs"]["tail"]
        status = evidence["k8s__pod_status"]
        limit = evidence["k8s__container_resources"]["memoryLimit"]
        assert status["reason"] == "OOMKilled" and status["exitCode"] == 137
        assert (answer["reason"], answer["exitCode"], answer["container"], answer["memoryLimit"]) == (
            status["reason"], status["exitCode"], status["container"], limit), answer
        result = {"agent": self.identity, "pod": pod, "task": self.task_id, "calls": calls,
                  "inference": self.inference, "answer": answer, "seconds": round(elapsed, 3),
                  "tokens": sum(item["input"] + item["output"] for item in self.inference)}
        print("AGENT", json.dumps(result), flush=True)
        return result, evidence


def save(api, discovery):
    result, _ = discovery
    traces = [call["trace"] for call in result["calls"]]
    report = api("/recipes/from-flights", {"trace_ids": traces, "name": NAME, "version": "1.0.0",
                                          "expected_inputs": ["namespace", "pod"],
                                          "description": DESCRIPTION})
    recipe = report["snapshot"]["tool_recipes"][NAME]
    assert report["passed"] and set(recipe["inputs"]) == {"namespace", "pod"}
    assert sum("step" in step["arguments"].get("container", {}) for step in recipe["steps"]) == 2
    api("/promote", {"report_id": report["id"], "approved": False}, expected=400)
    assert not api("/snapshot")["snapshot"].get("tool_recipes")
    activated = api("/promote", {"report_id": report["id"], "approved": True})
    assert activated["revision"] == report["candidate_revision"]
    print("PUBLISHED", json.dumps({"report": report["id"], "revision": activated["revision"],
          "checks": len(report["cases"]), "recipe": recipe}), flush=True)


def compare(api, port, sources, namespace, pairs):
    direct = Agent(api, port, "baseline", sources)
    batched = Agent(api, port, "batched", sources)
    reuse = Agent(api, port, "consumer", [SAVED])
    args = {"namespace": namespace, "pod": "renderer"}
    # Warm both MCP sessions and the model before alternating the measured order.
    second, evidence = reuse.diagnose(**args)
    assert second["answer"]["container"] == "worker" and second["answer"]["memoryLimit"] == "64Mi"
    raw, _ = reuse.post("/tools/" + NAME, args)
    assert {r["tool"]: r["data"] for r in raw["results"]} == evidence
    assert direct.diagnose(**args)[1] == evidence
    assert batched.diagnose(**args, batch=True)[1] == evidence
    print("PASS REST and MCP agree for the second pod, including changed container and limit", flush=True)
    print("MEASURED", flush=True)
    agents = [direct, batched, reuse]
    measurements = {agent.identity: [] for agent in agents}
    for i in range(pairs):
        offset = i % len(agents)
        for agent in agents[offset:] + agents[:offset]:
            result, observed = agent.diagnose(**args, batch=agent is batched)
            assert observed == evidence
            measurements[agent.identity].append(result)
    for runs in measurements.values():
        for run in runs:
            for item in run["inference"]:
                flight = api("/flights/" + item["trace"])
                assert (flight["input_tokens"], flight["output_tokens"]) == (item["input"], item["output"])
            for call in run["calls"]:
                flight = api("/flights/" + call["trace"])
                assert flight["task_id"] == run["task"] and flight["status"] == 200
                if call["name"] == SAVED:
                    children = [item["reason"] for item in flight["decisions"] if item["verdict"] == "ok"]
                    assert len(children) == len(sources)
                    assert all(api("/flights/" + child)["parent_trace"] == call["trace"] for child in children)
    summary = {"pairs": pairs}
    for field in ("tokens", "seconds"):
        values = {name: median(run[field] for run in runs) for name, runs in measurements.items()}
        summary[field] = {**values, "reduction_percent": {
            name: round((1-values["consumer"]/values[name])*100, 2) for name in ("baseline", "batched")}}
    print("RESULT", json.dumps(summary), flush=True)
    return summary
