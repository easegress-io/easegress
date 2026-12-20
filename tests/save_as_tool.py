#!/usr/bin/env python3
"""Regression coverage for capture, publication, permissions and reuse via the real eg binary."""
import http.server
import json
from pathlib import Path
import tempfile
import threading

from e2e import Fixture, free_port, gateway, request
from oom_agent import Agent


class Directory(Fixture):
    calls = []

    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        method = message["method"]
        if method == "notifications/initialized":
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        result = {}
        if method == "tools/call":
            params = message["params"]
            args = params["arguments"]
            self.calls.append(params)
            if params["name"] == "lookup":
                if args["account"] == "failed":
                    result = {"isError": True, "content": [{"type": "text", "text": "offline"}]}
                else:
                    result = {"structuredContent": {"key": "account-" + args["account"]}}
            else:
                value = {"owner": args["key"], "active": True}
                result = {"content": [{"type": "text", "text": json.dumps(value)}]}
        self.reply({"jsonrpc": "2.0", "id": message.get("id"), "result": result})


def main():
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Directory) as server, \
            tempfile.TemporaryDirectory(prefix="eg-saved-") as folder:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        directory = Path(folder)
        config = directory / "snapshot.json"
        sources = ["db__lookup", "db__owner"]
        config.write_text(json.dumps({"targets": {"db": {"kind": "tool",
            "url": f"http://127.0.0.1:{server.server_port}/mcp"}}, "recipe_sources": sources}))
        admin, port = free_port(), free_port()
        address = f"http://127.0.0.1:{port}"
        name = "saved__lookup_owner"
        path = address + "/tools/lookup_owner"
        inputs = {"account": "changed"}
        try:
            with gateway(directory, config, admin, port):
                api = Agent.admin(admin, directory / "state/admin.token")
                source = Agent(api, port, "original", sources)
                other = Agent(api, port, "second", sources)

                def call(agent, tool, **args):
                    return agent.mcp("tools/call", {"name": tool, "arguments": args})[1]

                first = call(source, sources[0], account="private-value")
                second = call(source, sources[1], key="account-private-value")
                foreign = call(other, sources[1], key="account-private-value")
                initial = api("/snapshot")
                stage = {"name": "lookup_owner", "version": "1.0.0", "description": "Find an account owner",
                         "trace_ids": [first, second]}
                for ids in ([first, first], [first, foreign], [], [first, "missing"]):
                    api("/recipes/from-flights", {**stage, "trace_ids": ids}, expected=400)
                failed = api("/recipes/from-flights", {**stage, "expected_inputs": ["wrong"]})
                assert not failed["passed"]
                api("/promote", {"report_id": failed["id"], "approved": True}, expected=400)
                report = api("/recipes/from-flights", stage)
                assert report["passed"] and len(Directory.calls) == 3
                assert "private-value" not in json.dumps([report, api("/flights")])
                assert request(path, inputs, source.token)[0] == 404
                api("/snapshot", {"snapshot": report["snapshot"], "expected_revision": initial["revision"]},
                    method="PUT", expected=400)
                api("/twin", {"snapshot": report["snapshot"], "cases": [{}]}, expected=400)
                api("/promote", {"report_id": report["id"]}, expected=400)
                competing = api("/recipes/from-flights", {**stage, "name": "another"})
                api("/promote", {"report_id": report["id"], "approved": True})
                api("/promote", {"report_id": competing["id"], "approved": True}, expected=400)
                api("/recipes/from-flights", stage, expected=400)
                assert api("/flights/" + report["id"])["decisions"][0]["verdict"] == "approved"
                print("PASS private capture, offline Twin, scoped traces, approval and stale revisions")

            with gateway(directory, config, admin, port):
                consumer = Agent(api, port, "consumer", [name])
                tools, _ = consumer.mcp("tools/list", {})
                assert [tool["name"] for tool in tools["tools"]] == [name]
                assert tools["tools"][0]["inputSchema"]["required"] == ["account"]
                assert request(path, inputs, source.token)[0] == 403
                assert request(path, inputs)[0] == 401
                assert request(path, {"account": 1}, consumer.token)[0] == 400
                assert request(path, {**inputs, "key": "injected"}, consumer.token)[0] == 400
                direct = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": sources[0], "arguments": inputs}}
                assert "error" in request(address + "/mcp", direct, consumer.token)[1]
                assert len(Directory.calls) == 3
                result, trace = consumer.mcp("tools/call", {"name": name, "arguments": inputs})
                assert result["structuredContent"]["results"][1]["data"]["owner"] == "account-changed"
                assert request(path, inputs, consumer.token)[1] == result["structuredContent"]
                assert sum(f.get("parent_trace") == trace for f in api("/flights")) == 2
                assert request(path, {"account": "failed"}, consumer.token)[0] == 502
                assert len(Directory.calls) == 8
                limited = api("/tasks", {"identity":"low", "name":"limited", "expires_in_seconds":300,
                                         "tools":[name], "request_limit":1})
                assert request(path, inputs, limited["token"])[0] == 429
                assert len(Directory.calls) == 9
                print("PASS fresh dependencies, restart, MCP and HTTP parity, type checks, quota and fail-fast")
                current = api("/snapshot")
                restricted = current["snapshot"]
                restricted["policies"]["block"] = {"denied_tools": [sources[1]]}
                restricted["mcp_policies"] = ["block"]
                newer = api("/snapshot", {"snapshot": restricted, "expected_revision": current["revision"]}, "PUT")
                assert request(path, inputs, consumer.token)[0] == 403
                assert consumer.mcp("tools/list", {})[0]["tools"] == []
                assert len(Directory.calls) == 9
                api("/snapshots/" + initial["revision"] + "/rollback", {"expected_revision": newer["revision"]})
                assert request(path, inputs, consumer.token)[0] == 404
                assert consumer.mcp("tools/list", {})[0]["tools"] == []
                print("PASS policy tightening and rollback remove access to both entry points")
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
