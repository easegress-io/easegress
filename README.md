# Easegress V3

Easegress connects AI applications, models, tools and services through a programmable Rust gateway.
The desktop control tower and enterprise data plane use the same snapshot format, policy engine and traffic implementation.

## Run locally

```sh
cargo run -p eg --features wasm -- up
```

The control tower listens on `http://127.0.0.1:19080` and the gateway on `http://127.0.0.1:19081`.
The CLI prints the path to the local admin token.
Open the control tower, enter that token, add a model or service, and issue a task token for your application.
The desktop application unlocks its own local workspace automatically.

```sh
make desktop
```

Package the desktop app with Tauri's CLI from the `desktop` directory.

```sh
cargo tauri build --bundles app
```

## One configuration, one history

`Listener`, `Target`, `Policy` and `Flow` define gateway behavior.
Routes connect incoming paths to targets or flow graphs.
A candidate is compiled before activation.
Publishing compares its base revision with the current revision, so a stale change cannot overwrite a newer one.
New requests use the new immutable snapshot while in-flight requests retain their original snapshot.

```sh
cargo run -p eg --features wasm -- check examples/personal.yaml
cargo run -p eg --features wasm -- up --config examples/personal.yaml --capture-bodies
```

The examples use local services and credential references.
Keep upstream keys in the OS keyring or environment and reference them with `keyring:NAME` or `env:NAME`.
Task tokens contain no upstream credentials.
Budget reservations, spent usage and revocations persist independently of configuration history.

## Control surfaces

The control tower exposes connections, policy and flow editing, decision records, tasks, approvals, twin reports and configuration history.
The authenticated admin MCP endpoint is `/api/mcp` on the control port.
The task-authenticated federated MCP endpoint is `/mcp` on the gateway port.
HTTP and stdio MCP servers can be connected as tool targets.

```sh
EASEGRESS_TASK_TOKEN='<task token>' eg mcp-bridge --url http://127.0.0.1:19081/mcp
EASEGRESS_TASK_TOKEN='<task token>' eg connect claude-code --config /path/to/settings.json
```

Client configuration changes create private backups.
Restore checks that the managed configuration has not been edited before replacing it.

## Save as Tool

In a snapshot, list the read-only MCP operations that an operator may turn into a Recipe.
Use the names returned by `tools/list`, including the target prefix.
For example, the [Kubernetes reader](examples/kubernetes_read.py) uses a namespace-scoped kubeconfig with read access to Pods, Pod logs and events.

```yaml
targets:
  k8s:
    kind: tool
    command: [python3, examples/kubernetes_read.py, --namespace, demo, --kubeconfig, /path/to/reader.yaml]
recipe_sources:
  - k8s__pod_status
  - k8s__container_resources
  - k8s__pod_events
  - k8s__container_logs
```

Run the source calls under one task and open **Black box → Save as Tool**.
Choose up to 16 successful calls from that task at the current revision, give the tool a name, version and description, then run Twin.
The capture stores field names, JSON types and task-scoped value fingerprints.
Identical arguments with matching names share an input.
When a new argument matches an earlier output by name and value, the generator binds it to the most recent matching step.
Review the inferred dependencies and returned fields before selecting **Approve & publish tool**.
Twin checks the recorded bindings and invalid inputs offline.
The published tool executes the approved steps in order against live services and stops on the first failed step or unexpected result shape.

For automation, send this body to `POST /api/recipes/from-flights` on the authenticated control port, with the trace IDs in execution order.
The optional `expected_inputs` check rejects an unexpected public interface.

```json
{
  "name": "diagnose_oom",
  "version": "1.0.0",
  "description": "Collect termination state, limits, events and logs for a pod.",
  "trace_ids": ["<status trace>", "<resources trace>", "<events trace>", "<logs trace>"],
  "expected_inputs": ["namespace", "pod"]
}
```

Inspect the candidate under `snapshot.tool_recipes` and post `{"report_id":"<id>","approved":true}` to `/api/promote` within ten minutes.
The approval binds both entry points to the reviewed snapshot.
Grant a second task `tools: [saved__diagnose_oom]` to call the composition.
Direct access to individual source tools requires a separate grant.
Source policies, identity denials, rate limits and task quotas apply to each underlying read.
Choose a newer semantic version to replace a tool or restore a previous snapshot to roll back.

```sh
curl -H "Authorization: Bearer $EASEGRESS_TASK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"namespace":"demo","pod":"renderer"}' http://127.0.0.1:19081/tools/diagnose_oom
curl -H "Authorization: Bearer $EASEGRESS_TASK_TOKEN" -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"saved__diagnose_oom","arguments":{"namespace":"demo","pod":"renderer"}}}' \
  http://127.0.0.1:19081/mcp
```

## Stream a file upload

Direct HTTP service routes and managed HTTPRoutes stream request bodies as the upstream reads them.
For example, save this snapshot and start the gateway with `eg up --config uploads.yaml` alongside an upload service on port 9000.

```yaml
targets:
  files: {kind: service, url: "http://127.0.0.1:9000"}
routes:
  - name: uploads
    prefix: /upload
    methods: [POST, PUT]
    target: files
```

Use a task token for the uploads route and send a file with `curl -H "Authorization: Bearer $EASEGRESS_TASK_TOKEN" -F file=@archive.tar http://127.0.0.1:19081/upload`.
The proxy preserves known lengths and forwards unknown lengths with streaming framing.
The 4 MiB buffer limit applies to flows, model requests, routes or targets with policies, per-input pricing, retries, mirrors and JSON replay capture.
Listener authorization can impose its own request body limit.

## Try a model on selected tasks

In **Twin & history**, choose **Try a model** and select a direct model route such as `models` in [the personal example](examples/personal.yaml).
Choose a destination, model ID, token prices and eligible tasks, then set the failure count and duration.
Run the offline checks and approve the live canary.
Only requests with the selected task IDs on that route use the candidate.
The panel shows the first streamed token latency, completed attempts, failures and cost.
Stop the trial from the panel or let it expire.

For API clients, submit a candidate snapshot and test cases to `POST /api/twin`.
Change just the model target or the route's choice of model, keeping its policies intact.
Use a passing report that exercised the route to start the trial on the same admin endpoint with `POST /api/twin/canary`.

```json
{
  "report_id": "<Twin report ID>",
  "route": "models",
  "task_ids": ["<task ID>"],
  "failure_threshold": 1,
  "duration_seconds": 1800,
  "approved": true
}
```

Each SQLite workspace or shared Redis namespace supports one active trial with 1 to 100 task IDs, 1 to 100 cumulative failures and a lifetime of 1 to 86400 seconds.
Replicas use the candidate only when their active revision matches the report's base.
Upstream HTTP 429, 5xx and transport failures count toward rollback.
The triggering request returns its error and subsequent requests use the base model once the threshold is reached.
An upstream 503 with no usage releases the model reservation, while explicit usage is billed at the candidate rates.
The task's request count includes the failed request.
Use `GET /api/twin/canary` on any replica for the current or last trial and `POST /api/twin/canary/{id}/stop` to stop it early.
Publishing a different base revision ends the trial.
To roll out a successful candidate, run Twin again and follow the regular approval and publication process.

## Enterprise operation

Use `--enterprise` to require a passing twin report and explicit approval before promotion.
Use `--redis-url-env VARIABLE --namespace NAME` to share task identities, budgets, request allowances, revocations and tool approvals between nodes.
Use `--control-plane URL --provider-token env:VARIABLE` to follow an approved control-plane snapshot.
Use `--kubernetes-snapshot NAMESPACE/NAME` to consume a Kubernetes Snapshot resource with projected service-account credentials.
Use `--otlp-endpoint URL/v1/traces` to export decision traces.
The admin API remains bound to loopback and can be reached through an authenticated administrative tunnel or a Kubernetes port-forward.

## Verify

```sh
make fmt
make vet
make test
make integration_test
REDIS_SERVER=/path/to/redis-server python3 tests/distributed.py
```

Traffic tests create loopback fixtures and isolated data directories.
The component tests exercise the WIT contract, memory limits and fuel exhaustion.
See [acceptance requirements](docs/acceptance.md) for the full desktop and cluster workflow.

## Development

The Rust workspace lives at the repository root.
See [AGENTS.md](AGENTS.md) and [CONTRIBUTING.md](CONTRIBUTING.md) for the current development workflow.
The historical V2 release notes remain in `CHANGELOG.md`.

For Kubernetes resource layout, publication and namespace-level egress enforcement, see [Kubernetes deployment](deployments/kubernetes/README.md).

For operating-system proxy, transparent IP routing, authenticated HTTPS previews and installing Recipes, see [desktop integration](docs/desktop-integration.md).
For company login and role configuration, see [enterprise SSO](docs/enterprise-sso.md).
