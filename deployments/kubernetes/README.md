# Run Easegress on Kubernetes

The deployment consumes a named Snapshot resource over the Kubernetes API and runs two gateway replicas.
The service account can read the active resource.
The loopback admin API is available through an authorized port-forward to a pod.
Task state and decision records are shared through Redis.

## Deploy

1. Build the gateway image using the root Dockerfile and make the image available to your cluster.
2. Create a namespace for the gateway and provision Redis appropriate for that environment.
3. Store the Redis URL in the `easegress-redis` Secret under the `url` key.
4. Install `snapshot-crd.yaml` and create the namespace's `active` Snapshot.
5. Set the container image in `gateway.yaml` and apply it in the namespace.
6. Verify that both replicas become Ready and that their admin endpoints report the expected revision.

The Snapshot resource uses this shape.

```yaml
apiVersion: gateway.easegress.io/v1alpha1
kind: Snapshot
metadata:
  name: active
  namespace: gateway
spec:
  snapshot:
    schema: 1
    description: Team gateway
    targets:
      service:
        kind: service
        url: http://service.gateway.svc.cluster.local
    routes:
      - name: app
        prefix: /api
        methods: [GET]
        target: service
```

## Change a configuration

Run the candidate through the enterprise admin API and review the Twin report.
After approval, publish the candidate snapshot through your Kubernetes deployment process.
Give publication rights to the release identity and leave the gateway service account read-only.
For concurrent publishers, use the Kubernetes resource version when replacing the active resource.
Check the revision on every replica before declaring the rollout complete.
Restore the preceding resource to roll back a change.
Task budgets, approvals and revocations persist in Redis independently of snapshots.

## Sandbox egress

Apply `sandbox-network-policy.yaml` in the gateway namespace and label managed sandbox pods `easegress.io/isolated-sandbox=true`.
The policy allows DNS and traffic to the gateway.
It requires a Kubernetes network implementation that enforces NetworkPolicy.
Issue task credentials scoped to the necessary routes and tools.
Verify both gateway access and denial of direct upstream access from a sandbox.

## Acceptance

The test creates a dedicated namespace using an explicitly supplied kubeconfig.
Make the Easegress, Redis, Qdrant and fixture images available before running it.
The fixture image must provide Python 3 and a shell.

```bash
python3 tests/kubernetes.py --kubeconfig /path/to/isolated/kubeconfig --image easegress:v3-acceptance
```

Use `--ollama` to add an actual model request against an Ollama endpoint reachable from the test namespace.
The test uses provider fixtures for protocol, billing and approval assertions.
It uses a running Qdrant service for cache hits and an HTTP receiver to check received OTLP payloads.

## Gateway API HTTP routing

Install the standard Gateway API CRDs before applying `gateway-api.yaml`.
Use a ClusterRoleBinding that grants the namespace's `easegress-gateway-api` ServiceAccount the `easegress-gateway-class` role.
Run the data plane with that ServiceAccount and `--kubernetes-gateway NAMESPACE/GATEWAY`.
Expose the data plane's port through a Kubernetes Service that maps the Gateway listener port to the data-plane listener.
Create a Gateway of class `easegress` and attach same-namespace HTTPRoutes.
The reconciler applies the host, exact path, segment prefix and HTTP method and forwards to a same-namespace Kubernetes Service port.
Each rule accepts one Service backend.
Extended filters, weighted and cross-namespace backends, other route kinds, and listener certificate management are outside the current reconciler.
Inspect HTTPRoute `Accepted` and `ResolvedRefs` conditions when a route is rejected.
Run `tests/gateway_api.py` against an isolated cluster to verify actual Standard API objects, traffic and reconciliation.

### Managed Gateway deployments

Apply the Standard Gateway API CRDs and `gateway-fleet-rbac.yaml`.
Set both image references in `gateway-fleet.yaml` to your build, select a unique controller name when running multiple Gateway API controllers, and apply the manifest.
The manifest uses a single controller Deployment with the Recreate strategy so upgrades cannot reconcile the same Gateway from two controller versions.
In every namespace where Gateways can be created, provision the same dedicated data-plane ServiceAccount name and bind that identity to the `easegress-gateway-data-plane` ClusterRole.
The roles allow reading referenced certificate Secrets and writing Gateway or HTTPRoute status.
Install these roles only in clusters where these workloads are trusted with those permissions.

Create a GatewayClass with a `controllerName` that identifies this deployment.
Run the controller in the cluster with its own service account and configure the registry image used by its data planes.

```sh
eg gateway-controller --controller-name easegress.io/managed-gateway-controller \
  --image registry.example.com/easegress:v3 --account easegress-gateway-api
```

The controller creates a ClusterIP Service and two data-plane replicas per Gateway and requests topology spread across nodes.
Use an external load-balancing layer if clients outside the cluster need access.
Managed HTTPRoutes support path, host, header, query and method matching, weighted Services, cross-namespace ReferenceGrants, and HTTP header, redirect and rewrite filters.
HTTPS listeners terminate TLS with referenced Kubernetes Secrets.
`GRPCRoute` uses HTTP/2 and can match exact services, methods and request headers.
`TCPRoute` and `UDPRoute` forward streams and datagrams to weighted Service backends.
`TLSRoute` uses ClientHello SNI for routing and supports passthrough and termination.
Static Gateway IP addresses are allocated through the Kubernetes Service API and must be available in the cluster's Service network.

Managed Gateways support ListenerSets admitted by their `allowedListeners` policy.
Routes can select the Gateway or a ListenerSet as a parent, and the controller publishes status on each resource.
For upstream TLS, attach a BackendTLSPolicy to the backend Service or Service port.
The data plane verifies the backend certificate against the configured trust roots and checks the selected hostname or SAN.
The Gateway can present a client certificate from its configured Secret.
Frontend client certificate validation is configured at Gateway scope, with optional per-port overrides.
The managed HTTPS server negotiates the listener by SNI and returns HTTP 421 when a request selects a different listener.
The controller propagates Gateway infrastructure labels and annotations to its workload and Service.

On the Experimental channel, ClusterTrustBundle references can supply frontend and upstream trust roots.
Experimental Cluster addresses use the cluster's Service network.
The experimental listener request filter supports HTTP ExternalAuth before route matching.

Run the upstream Gateway API conformance suite at the version installed in the cluster.
Use a dedicated test cluster and run the suite inside its network so the runner can reach Gateway Service addresses.
Select the `GATEWAY-HTTP` profile and your managed GatewayClass.
Set `-supported-features` explicitly to `Gateway,HTTPRoute,ReferenceGrant` for the core HTTP run and use `-report-output` to retain the upstream result.
