# V3 acceptance requirements

This document records the user-facing workflows required by the Neon blueprint.
A compiled binary alone does not establish acceptance.

## Desktop workflow

1. Launch the packaged desktop application into a new private workspace.
2. Confirm automatic login, the menu-bar or tray entry, background operation and reopening after closing the main window.
3. Discover installed AI clients and running local model services.
4. Connect a client through the UI, preserve its unrelated settings, migrate selected credentials to the OS keyring and verify a real request from that client.
5. Restore its original configuration and verify that its temporary access is revoked.
6. Issue a model request containing personal information and verify masking before the provider and restoration for the original user.
7. Run an allowed MCP read, an approval-gated write, a one-time approval, a permanent denial and an attempted direct call to a hidden tool.
8. Change gateway behavior through the assistant and through the admin MCP interface.
9. Verify the generated change with normal, adversarial and streaming cases in an isolated twin.
10. Publish and roll back the revision while traffic is in flight.
11. Install, upgrade and roll back a bounded Wasm policy through the recipe workflow.
12. Share a local HTTP service through a password-protected HTTPS endpoint with expiry and revocation.
13. Inspect request decisions, provider usage, task budgets and the complete change history.
14. Restart the application and verify persistence and cleanup of task-owned child processes.

## Enterprise workflow

1. Deploy the same gateway image into an isolated Kubernetes namespace.
2. Use at least two data-plane replicas, an approved configuration source, a shared state store and an OTLP collector.
3. Verify model, HTTP, HTTP/2 gRPC, WebSocket, MCP and egress traffic through the deployed service.
4. Verify tenant and task isolation, shared budget reservations, rate limits and cross-node revocation.
5. Verify that sandboxes receive scoped virtual credentials and cannot bypass the gateway's egress boundary.
6. Publish a candidate only after its twin report passes and an authorized operator approves it.
7. Observe the same revision on all replicas and verify configuration recovery after a replica restart.
8. Verify continued traffic during control-plane failure and reject invalid or stale configuration updates.
9. Verify cross-node tool approval, permanent denial, policy decisions and identity-aware traces.
10. Exercise semantic caching against a running vector service and verify identity separation and expiry.
11. Scale the data plane and perform a rolling replacement while driving requests.
12. Roll back a revision and verify that spent usage and revocations persist.

## Evidence

Record the exact source revision or source digest, deployment image, platform, commands, request IDs and observed results.
Keep secrets and user data out of evidence files.
Mark fixture-backed verification separately from live model, native desktop and Kubernetes verification.
Measure package size, startup latency and resident memory directly.
Claims about model quality, savings, global rollout latency and platform support require their own measurements.

## Save as Tool and Kubernetes OOM diagnosis

Run `python3 tests/save_as_tool.py` against a freshly built gateway to check publication, policy and lifecycle behavior on loopback.
For a live run, use an isolated cluster and an Ollama model supporting JSON schema output.
The test creates two memory-limited Pods, a namespace-scoped reader and a one-hour credential, and deletes the test namespace on exit.

```sh
python3 tests/kubernetes_oom.py --kubeconfig "$KUBECONFIG" \
  --ollama http://127.0.0.1:11434 --model llama3.2:latest --pairs 6
```

In the live acceptance run the two Pods ran on separate Linux VMs in a K3s cluster on one Mac.
Kubernetes reported `OOMKilled` with exit code 137 on both.
The first task queried status, container resources, events and logs for `importer` (container `loader`, 48 MiB limit).
Headless Chrome selected those four traces in Black box, inspected the Twin checks and approved version 1.0.0 of `diagnose_oom`.
The control API rejected a publication request with approval set to false.
The HTTP and MCP calls agreed on fresh evidence for a different Pod, `renderer` (container `worker`, 64 MiB limit).
The consumer task held only the saved tool grant and a planner route grant.

The local agent harness uses a fresh conversation for each run.
The model selects tools from the available schemas and the client binds named inputs from the request and previous results.
The batched planner can select several independent tools per turn.
All modes execute the same four Kubernetes reads and send the same sorted evidence to the final model call.
One warm-up per mode precedes six rounds with rotating execution order.
Elapsed time runs from MCP discovery through the final diagnosis, excluding one-time capture, review and publication.
Token counts include prompt and completion tokens returned by Ollama and checked against gateway flight records.

| Mode | Model calls | Agent tool calls | Median tokens | Median seconds |
| --- | ---: | ---: | ---: | ---: |
| One tool per turn | 5 | 4 | 1665 | 4.565 |
| Batched planning | 3 | 4 | 955 | 3.048 |
| Saved tool | 2 | 1 | 531 | 2.423 |

All 18 measured diagnoses agreed on the termination reason, exit code, container and limit.
These measurements use one local model and one workload.

## HTTP uploads and task canaries

Build `eg` with Wasm enabled, install the Snapshot and Gateway API CRDs and load the same gateway image on both nodes.
The cluster scripts create temporary namespaces and the managed upload test creates uniquely named GatewayClass and RBAC resources.
The canary test needs an Ollama service reachable from the fixture pod with both requested models installed.

```sh
python3 tests/uploads.py
python3 tests/canary.py
python3 tests/managed_uploads.py --kubeconfig "$KUBECONFIG" --image "$EG_IMAGE"
python3 tests/cluster_canary.py --kubeconfig "$KUBECONFIG" --image "$EG_IMAGE" \
  --ollama "$OLLAMA_URL" --base-model llama3.2:latest --candidate-model qwen2.5:0.5b
```

The two-node runs used separate ARM64 Linux VMs on one host, with the controller and both data planes using `easegress:v3-canary-02` (OCI manifest `sha256:f588badda082d8aa358add607d7637fb834a34c5557c1191a90263935962e789`).
Both nodes reported image ID `sha256:fe38da49f4a04fe45a4fb0cc0a5c38e6f55e3a948acd28a8e822691a32ab12a9`.

The standalone gateway and the fleet-managed HTTPRoute each forwarded a 64 MiB multipart file and a 64 MiB chunked body.
The client withheld the rest of each upload until the backend reported receiving the first block.
Both backends verified byte counts and SHA-256 digests, and observed cancellation when the client closed mid-upload.
Standalone HTTP/2 and HTTP/3 requests also delivered the full 64 MiB with the same payload digest.
The local suite checked rejection before upstream contact on a size-limited route.

The enterprise run used Redis for shared state and a fault injector in front of real Ollama inference.
Both replicas selected Qwen for the canary task while a second task with the same identity stayed on Llama.
An injected HTTP 503 on the second replica ended the trial, and the next request on each replica returned Llama.
At test rates of 1 and 2 micro-USD per input and output token for Llama and 3 and 5 for Qwen, the six selected requests cost 308 micro-USD (32 + 106 + 106 + 0 + 32 + 32).
The control request cost 32 micro-USD.
Both task and policy ledgers agreed and showed zero outstanding reservations.
A separate test injected a 503 with explicit usage of two input tokens and one output token and verified a single charge of 11 micro-USD.
Additional checks covered simultaneous failures on both nodes, expiry, stale stop requests, manual rollback, revocation and SQLite restart.
Headless Chrome exercised task selection, approval, pricing, automatic rollback feedback and manual stop.

## Local verification on 2026-12-10

The Rust workspace was exercised on macOS ARM64 and the enterprise image on Linux ARM64.
The desktop acceptance used a packaged Tauri app, a private workspace, a synthetic Cursor configuration and a real Ollama `qwen2.5:3b` model.
The macOS Keychain check stored a synthetic key and removed it after the test.
The browser acceptance used headless Chromium to check the navigation, connection form and responsive layout.

The enterprise acceptance ran in an isolated Lima K3s cluster.
The K3s cluster uses one Kubernetes node and was scaled from two to three gateway replicas.
An isolated sandbox generated traffic through the gateway and was denied a direct upstream connection.
The cluster exercised real Redis, real Qdrant, and Ollama through the deployed Service.
The suite verified shared approval, OTLP HTTP receipt, candidate publication, invalid configuration recovery, cached service during loss of the configuration resource, replica scaling, continuous traffic during rolling replacement, and rollback with retained usage and revocation.
Run `tests/kubernetes.py` to reproduce those checks.

Local protocol coverage includes gRPC HTTP/2 trailers, WebSocket frame forwarding and HTTPS over QUIC for HTTP/3.
The suite also exercises denied requests and incomplete streams through isolated policy and protocol fixtures, Wasm activation and rollback, monthly budget fallback and request-local privacy masking.

The packaged desktop workflow can be repeated on macOS with a running Ollama instance and an installed test model.

```sh
swiftc tests/desktop_windows.swift -o /tmp/eg-desktop-windows
python3 tests/desktop.py --app target/release/bundle/macos/Easegress.app --window-reader /tmp/eg-desktop-windows
```

The optional window reader checks that the approval appears in a separate native window.
The test completes approval through the embedded admin API and confirms the MCP client can retry the same action.
The local desktop tests exercise Keychain, imported stdio tools, revocation, replay capture and an Ollama-generated configuration patch.

The macOS ARM64 release application is 33.89 MiB and passed the native acceptance script.
The release test displayed a separate approval window and used Ollama to propose a description patch, run Twin checks, publish the revision and roll it back.
The latest cluster acceptance used image `easegress:v3-rust-004` with local OCI manifest digest `sha256:5347792f790d451f08b92d52b5b353dbc1c404797c43735e503641a91f10b01d`.
The three replicas remained ready after the final test in namespace `easegress-v3-release`.

## Blueprints exercised on 2026-12-10

The latest enterprise image is `easegress:v3-blueprint`, OCI digest `sha256:b7568a188902bc2eca4e7c14f12b29a843dee25800b5dc65bcd23ddf170f2588`.
The release cluster uses two separate Linux VMs on the same physical host.
The acceptance suite proved that initial replicas used distinct nodes and the service scaled to three replicas.
It exercised real Ollama, Redis, Qdrant, cross-replica approval, OTLP receipt, cached serving, and rolling replacement and rollback.
The current acceptance namespace is `easegress-v3-blueprint-final`.

The Gateway API suite deployed actual GatewayClass, Gateway, HTTPRoute, and Service objects on the same two-node cluster.
It checked HTTP hostname, exact and segment-prefix matching, method restrictions, live updates, and the rejection and status of an invalid Service reference.
The exercised Gateway API subset and deployment instructions are documented in [the Kubernetes guide](../deployments/kubernetes/README.md).

The feature suite used a real TLS listener and separate test hostnames.
It checked the generated password, credential rejection, expiration, and revocation.
It also exercised a digest-pinned Wasm Recipe through Twin staging, publish, upgrade, and rollback.
The TLS OIDC test provider returned signed claims and enforced PKCE.
The test proved operator write access, viewer read access, and denial of an unassigned subject.
Production identity providers and public wildcard DNS require environment-specific setup.

The macOS ARM64 release package passed embedded runtime, real Ollama, Keychain, approval window, client restore, and natural-language publication and rollback.
The tested system integration uses the operating system's PAC setting for client applications that support it.
It preserves end-to-end TLS for CONNECT.
Privacy restoration in streaming output remains outside these checks.
Twin replays policy and protocol fixtures without asserting live upstream equivalence or production savings.

The Linux ARM64 Debian package was installed with `dpkg` on Ubuntu 26.04 ARM64.
The acceptance script observed the GTK/WebKit window, used the embedded admin API, set real GNOME proxy preferences, sent HTTP and CONNECT traffic through the proxy, denied an out-of-scope destination, and restored both original preference values.
The test ran in an isolated graphical session with Xvfb and D-Bus.

The Windows x64 NSIS installer is built without a production signing certificate.
The package and Linux Debian package are in `target/release-packages` with SHA-256 checksums.

For an installed Linux package, run `dbus-run-session -- xvfb-run -a python3 tests/linux_package.py` inside a dedicated test user or VM.
The test modifies that profile's proxy preferences and restores them on exit.
Run `tests/desktop_package.ps1` in an interactive Windows test session and pass the installer and a writable result path.
The script uses a private test workspace and restores the Windows test user's proxy setting.
Keep the production loopback ports free in each test environment.

## Transparent TUN acceptance

Run `tests/tun_proxy_fixture.py --port 19930` on the test host and expose that loopback port to the VM through its host forwarding interface.
In the guest, run `tests/tun.py` with the privileged companion executable, the fixture's IP and port as `--proxy http://HOST:19930`, and the signed Wintun DLL path as `--wintun` on Windows if it is stored separately.
The test uses an isolated HTTP CONNECT fixture that accepts only the reserved address `203.0.113.87` and serves a fixed response.
It checks that a request with application proxy settings disabled reaches the fixture only while the adapter is active.
It verifies that the selected host route disappears and the previous default route survives both normal shutdown and forced termination.
The exercised systems are Windows 10 x64 and Ubuntu ARM64 virtual machines.

The Windows NSIS package and the Linux Debian package were also installed and exercised from the Transparent TUN dialog.
On both platforms Start TUN added the destination route and carried the direct TCP request, and Restore routes removed the route and retained the original default route.
The Windows run approved the native UAC prompt with a disposable administrator account.
The Linux run used a temporary PolicyKit rule scoped to the installed helper and the acceptance account.

## Managed Gateway API conformance

The first upstream Gateway API v1.7.0 Standard run passed 40 core and 13 extended cases for the `GATEWAY-HTTP` profile.
The suite ran on the worker in a two-node K3s cluster with each node in a separate Linux VM on the same physical host.
A direct traffic check traversed the worker, the Gateway replica on the control-plane node, and the echo backend on the worker.
Both Gateway replicas returned to separate nodes after the rolling update.
The subsequent five-profile run passed all Core cases for `GATEWAY-HTTP`, `GATEWAY-GRPC`, `GATEWAY-TLS`, `GATEWAY-TCP`, and `GATEWAY-UDP`.
It reported four failing extended cases on the initial image.
An official targeted run on the revised image reran those cases and ten related cases, and all fourteen passed.
The full report lists the extensions outside the run, including BackendTLSPolicy, client certificate validation, and ListenerSet.

The final v3 Gateway image completed full upstream v1.7.0 Standard and Experimental runs across HTTP, gRPC, TLS, TCP, and UDP.
Both runs used the same OCI manifest digest, with Gateway replicas scheduled on both nodes in each cluster.
Each report recorded 40 HTTP Core cases and 64 HTTP Extended cases passed, with no failures or skips in the selected profile results.
The Standard run used the two Linux VMs, and the Experimental run used a disposable two-node K3s cluster.
The runs used the official sequential option to isolate fixtures that share namespaces and ReferenceGrants.
Supplemental Experimental traffic checks verified Cluster-routable addresses, rejection of unsupported routability, ClusterTrustBundle verification in both TLS directions, and HTTP ExternalAuth before route selection.

The final Windows x64 NSIS installer completed with exit code 0 in a logged-in Windows 10 22H2 test account.
The release executable started the embedded gateway and was exercised through the admin API.
The Windows-specific smoke test enabled the scoped PAC via native WinINet and restored the prior setting.
Native Windows window creation was observed on the test desktop.
The Windows VM used an isolated writable overlay over the existing test image.
