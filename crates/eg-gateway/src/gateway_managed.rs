// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::*;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const GROUP: &str = "gateway.networking.k8s.io";
const API: &str = "/apis/gateway.networking.k8s.io/v1";
const ROUTE_TYPES: &[(&str, &str)] = &[
    ("HTTPRoute", "httproutes"),
    ("GRPCRoute", "grpcroutes"),
    ("TCPRoute", "tcproutes"),
    ("UDPRoute", "udproutes"),
    ("TLSRoute", "tlsroutes"),
];

#[derive(Clone, Copy)]
pub(crate) struct Inventory<'a> {
    pub routes: &'a Value,
    pub services: &'a Value,
    pub namespaces: &'a Value,
    pub grants: &'a Value,
    pub endpoints: &'a Value,
    pub tls: &'a crate::gateway_backend_tls::Policies,
    pub client_identity: std::result::Result<Option<&'a eg_core::GatewayCertificate>, &'static str>,
}

pub(crate) async fn reconcile_route_status(
    gateway: &Value,
    namespace: &str,
    name: &str,
    reader: &Reader<'_>,
    controller: &str,
    inventory: Inventory<'_>,
) -> Result<()> {
    let listeners = gateway["spec"]["listeners"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|listener| !listener_kinds(listener).is_empty())
        .collect::<Vec<_>>();
    let mut attached = Vec::new();
    for route in inventory.routes["items"].as_array().into_iter().flatten() {
        let source_ns = route["metadata"]["namespace"].as_str().unwrap_or_default();
        let route_name = route["metadata"]["name"].as_str().unwrap_or_default();
        let mut states = Vec::new();
        for parent in route["spec"]["parentRefs"].as_array().into_iter().flatten() {
            if !crate::gateway_listeners::owns_parent(gateway, parent, source_ns) {
                continue;
            }
            let scoped = listeners
                .iter()
                .copied()
                .filter(|listener| {
                    crate::gateway_listeners::matching_parent(
                        parent, source_ns, namespace, name, listener,
                    )
                })
                .collect::<Vec<_>>();
            let (applicable, rejected_reason) =
                matching_listeners(parent, route, &scoped, namespace, inventory.namespaces);
            let accepted = !applicable.is_empty();
            let mut resolution = None;
            if let Some((listener, hosts)) = applicable.first() {
                attached.push(route);
                resolution = compile_rules(
                    &mut Snapshot::empty(),
                    route,
                    0,
                    listener["name"].as_str().unwrap_or_default(),
                    hosts,
                    inventory,
                )?;
            }
            let generation = &route["metadata"]["generation"];
            states.push(json!({"parentRef":parent,"controllerName":controller,"conditions":[
                condition("Accepted",accepted,if accepted{"Accepted"}else{rejected_reason},generation),
                condition("ResolvedRefs",resolution.is_none(),resolution.unwrap_or("ResolvedRefs"),generation)
            ]}));
        }
        let mut previously_owned = false;
        for previous in route["status"]["parents"].as_array().into_iter().flatten() {
            if previous["controllerName"] == controller
                && crate::gateway_listeners::owns_parent(gateway, &previous["parentRef"], source_ns)
            {
                previously_owned = true;
                if let Some(state) = states
                    .iter_mut()
                    .find(|state| state["parentRef"] == previous["parentRef"])
                    && let Some(conditions) = state["conditions"].as_array_mut()
                {
                    for entry in previous["conditions"].as_array().into_iter().flatten() {
                        if let Some(current) = conditions
                            .iter_mut()
                            .find(|current| current["type"] == entry["type"])
                        {
                            if current["status"] == entry["status"] {
                                current["lastTransitionTime"] = entry["lastTransitionTime"].clone();
                            }
                        } else {
                            conditions.push(entry.clone());
                        }
                    }
                }
            } else {
                states.push(previous.clone());
            }
        }
        if previously_owned
            || states.iter().any(|state| {
                state["controllerName"] == controller
                    && crate::gateway_listeners::owns_parent(
                        gateway,
                        &state["parentRef"],
                        source_ns,
                    )
            })
        {
            states.sort_by_cached_key(|state| {
                (
                    state["controllerName"].to_string(),
                    state["parentRef"].to_string(),
                )
            });
            let Some((_, resource)) = ROUTE_TYPES.iter().find(|(kind, _)| route["kind"] == *kind)
            else {
                continue;
            };
            reader
                .put_parents(
                    &format!("{API}/namespaces/{source_ns}/{resource}/{route_name}"),
                    route,
                    states,
                )
                .await?;
        }
    }
    let relevant = crate::gateway_backend_tls::attached_services(inventory, &attached);
    inventory
        .tls
        .status(reader, gateway, controller, &relevant)
        .await?;
    Ok(())
}

fn matching_listeners<'a>(
    parent: &Value,
    route: &Value,
    listeners: &[&'a Value],
    namespace: &str,
    namespaces: &Value,
) -> (Vec<(&'a Value, Vec<String>)>, &'static str) {
    let source_ns = route["metadata"]["namespace"].as_str().unwrap_or_default();
    let mut applicable = Vec::new();
    let mut reason = "NoMatchingParent";
    for &listener in listeners {
        if !selects_listener(parent, listener) {
            continue;
        }
        if !route["kind"]
            .as_str()
            .is_some_and(|kind| listener_kinds(listener).contains(&kind))
            || !allowed_namespace(listener, namespace, source_ns, namespaces)
        {
            if reason == "NoMatchingParent" {
                reason = "NotAllowedByListeners";
            }
            continue;
        }
        let Some(hostnames) = intersect_hosts(listener, route) else {
            reason = "NoMatchingListenerHostname";
            continue;
        };
        applicable.push((listener, hostnames));
    }
    (applicable, reason)
}

pub(crate) struct Reader<'a> {
    pub client: &'a reqwest::Client,
    pub url: &'a str,
    pub token: &'a str,
}

impl Reader<'_> {
    pub(crate) async fn gateway_routes(&self) -> Result<Value> {
        let lists = futures_util::future::try_join_all(ROUTE_TYPES.iter().map(
            |(kind, resource)| async move {
                let response = self
                    .client
                    .get(format!("{}{API}/{resource}", self.url))
                    .bearer_auth(self.token)
                    .send()
                    .await?;
                if response.status() == StatusCode::NOT_FOUND && *kind != "HTTPRoute" {
                    return Ok::<_, anyhow::Error>(Vec::new());
                }
                let mut list: Value = response.error_for_status()?.json().await?;
                let mut items = list["items"]
                    .take()
                    .as_array_mut()
                    .map(std::mem::take)
                    .unwrap_or_default();
                for item in &mut items {
                    item["kind"] = json!(kind);
                }
                Ok(items)
            },
        ))
        .await?;
        Ok(json!({"items":lists.into_iter().flatten().collect::<Vec<_>>()}))
    }
    pub(crate) async fn get(&self, path: &str) -> Result<Value> {
        Ok(self
            .client
            .get(format!("{}{path}", self.url))
            .bearer_auth(self.token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    async fn put_parents(&self, path: &str, resource: &Value, parents: Vec<Value>) -> Result<()> {
        if semantically_same(&resource["status"]["parents"], &json!(parents)) {
            return Ok(());
        }
        self.patch_status(path, resource, json!({"parents":parents}))
            .await
    }
    pub(crate) async fn get_optional(&self, path: &str) -> Result<Value> {
        let response = self
            .client
            .get(format!("{}{path}", self.url))
            .bearer_auth(self.token)
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Value::Null);
        }
        Ok(response.error_for_status()?.json().await?)
    }
    pub(crate) async fn patch_status(
        &self,
        path: &str,
        resource: &Value,
        status: Value,
    ) -> Result<()> {
        let response = self
            .client
            .patch(format!("{}{path}/status", self.url))
            .bearer_auth(self.token)
            .header("content-type", "application/merge-patch+json")
            .json(&json!({
                "metadata":{"resourceVersion":resource["metadata"]["resourceVersion"]},
                "status":status
            }))
            .send()
            .await?;
        if response.status() != StatusCode::CONFLICT {
            response.error_for_status()?;
        }
        Ok(())
    }
}

pub async fn fetch(
    gateway: &Value,
    namespace: &str,
    name: &str,
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> Result<Snapshot> {
    let read = Reader { client, url, token };
    let (routes, services, namespaces, grants, endpoints, tls, sets) = tokio::try_join!(
        read.gateway_routes(),
        read.get("/api/v1/services"),
        read.get("/api/v1/namespaces"),
        read.get("/apis/gateway.networking.k8s.io/v1/referencegrants"),
        read.get("/apis/discovery.k8s.io/v1/endpointslices"),
        crate::gateway_backend_tls::Policies::read(&read),
        read.get_optional(crate::gateway_listeners::LIST),
    )?;
    let layout = crate::gateway_listeners::Layout::resolve(gateway, &sets, &namespaces);
    let gateway = &layout.gateway;
    let identity = gateway_identity(&read, namespace, gateway, &grants).await;
    let inventory = Inventory {
        routes: &routes,
        services: &services,
        namespaces: &namespaces,
        grants: &grants,
        endpoints: &endpoints,
        tls: &tls,
        client_identity: identity
            .as_ref()
            .map(Option::as_ref)
            .map_err(|reason| *reason),
    };
    let mut snapshot = Snapshot::empty();
    snapshot.description = format!("Managed Gateway {namespace}/{name}");
    let mut ports = BTreeSet::new();
    let mut listeners = Vec::new();
    for listener in gateway["spec"]["listeners"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let protocol = listener["protocol"].as_str().unwrap_or_default();
        if listener_kinds(listener).is_empty() {
            continue;
        }
        let Some(listener_name) = listener["name"].as_str() else {
            continue;
        };
        let port = u16::try_from(listener["port"].as_u64().unwrap_or(0))?;
        let udp = protocol == "UDP";
        let Some((_, _, bind)) = crate::gateway_fleet::ports(gateway)
            .into_iter()
            .find(|(advertised, is_udp, _)| *advertised == port && *is_udp == udp)
        else {
            continue;
        };
        let frontend_validation =
            match frontend_validation(&read, gateway, namespace, listener, &grants).await {
                Ok(value) => value,
                Err(reason) => {
                    tracing::warn!(
                        listener = listener_name,
                        reason,
                        "Gateway client CA unavailable"
                    );
                    continue;
                }
            };
        let tls = if terminates_tls(listener) {
            match tls_files(&read, namespace, listener, &grants).await {
                Ok(files) => Some(files),
                Err(error) => {
                    tracing::warn!(listener=listener_name,%error,"Gateway listener certificate unavailable");
                    continue;
                }
            }
        } else {
            None
        };
        if ports.insert((port, udp)) {
            let (certificate, private_key) = tls
                .as_ref()
                .filter(|_| protocol == "HTTPS")
                .map(|(cert, key)| (Some(cert.clone()), Some(key.clone())))
                .unwrap_or_default();
            snapshot.listeners.push(eg_core::Listener {
                name: if udp {
                    format!("gateway-udp-port-{port}")
                } else {
                    format!("gateway-port-{port}")
                },
                bind: format!("0.0.0.0:{bind}"),
                protocol: match protocol {
                    "HTTPS" => eg_core::ListenerProtocol::Https,
                    "TCP" => eg_core::ListenerProtocol::GatewayTcp,
                    "TLS" => eg_core::ListenerProtocol::GatewayTls,
                    "UDP" => eg_core::ListenerProtocol::GatewayUdp,
                    _ => eg_core::ListenerProtocol::Http,
                },
                target: None,
                certificate,
                private_key,
            });
        }
        listeners.push(listener);
        let request_filters = listener_filters(&mut snapshot, listener, namespace, inventory)
            .unwrap_or_else(|_| vec![eg_core::ListenerRequestFilter::Invalid]);
        snapshot.gateway_listeners.push(eg_core::GatewayListener {
            name: listener_name.into(),
            port,
            hostname: listener["hostname"].as_str().map(String::from),
            transport: match protocol {
                "TCP" => eg_core::GatewayTransport::Tcp,
                "TLS" => eg_core::GatewayTransport::Tls,
                "UDP" => eg_core::GatewayTransport::Udp,
                _ => eg_core::GatewayTransport::Http,
            },
            frontend_validation,
            request_filters,
            tls: if matches!(protocol, "TLS" | "HTTPS") {
                tls.map(|(certificate, private_key)| eg_core::GatewayCertificate {
                    certificate,
                    private_key,
                })
            } else {
                None
            },
        });
    }
    // Kubernetes ordering for otherwise-equal matches is timestamp, namespace, name, rule.
    let mut routes = routes["items"]
        .as_array()
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    routes.sort_by_key(|route| {
        (
            route["metadata"]["creationTimestamp"].as_str(),
            route["metadata"]["namespace"].as_str(),
            route["metadata"]["name"].as_str(),
        )
    });
    for (order, route) in routes.into_iter().enumerate() {
        let source_ns = route["metadata"]["namespace"].as_str().unwrap_or_default();
        let mut compiled_listeners = BTreeSet::new();
        for parent in route["spec"]["parentRefs"].as_array().into_iter().flatten() {
            if !crate::gateway_listeners::owns_parent(gateway, parent, source_ns) {
                continue;
            }
            let scoped = listeners
                .iter()
                .copied()
                .filter(|listener| {
                    crate::gateway_listeners::matching_parent(
                        parent, source_ns, namespace, name, listener,
                    )
                })
                .collect::<Vec<_>>();
            let (applicable, _) =
                matching_listeners(parent, route, &scoped, namespace, &namespaces);
            for (listener, hostnames) in applicable {
                let listener_name = listener["name"].as_str().unwrap_or_default();
                if compiled_listeners.insert(listener_name.to_owned()) {
                    compile_rules(
                        &mut snapshot,
                        route,
                        order,
                        listener_name,
                        &hostnames,
                        inventory,
                    )?;
                }
            }
        }
    }
    Active::compile(snapshot.clone())?;
    Ok(snapshot)
}

pub(crate) fn listener_filters(
    snapshot: &mut Snapshot,
    listener: &Value,
    namespace: &str,
    inventory: Inventory<'_>,
) -> std::result::Result<Vec<eg_core::ListenerRequestFilter>, &'static str> {
    let mut entries = Vec::new();
    let owner = &listener["_listenerSet"];
    let namespace = owner["namespace"].as_str().unwrap_or(namespace);
    for (index, filter) in listener["filters"]["requests"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let config = &filter["externalAuth"];
        if filter["type"] != "ExternalAuth" || config["protocol"] != "HTTP" {
            return Err("UnsupportedValue");
        }
        let target_name = format!(
            "listener-auth-{}-{index}",
            listener["name"].as_str().unwrap_or_default()
        );
        let (backend, problem) = compile_backend(
            snapshot,
            &config["backendRef"],
            &target_name,
            namespace,
            if owner.is_null() {
                "Gateway"
            } else {
                "ListenerSet"
            },
            inventory,
            5000,
        )
        .map_err(|_| "InvalidBackend")?;
        if let Some(problem) = problem {
            return Err(problem);
        }
        let target = backend["target"]
            .as_str()
            .or_else(|| backend["endpoints"][0].as_str())
            .ok_or("BackendNotFound")?;
        let strings = |value: &Value| {
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        entries.push(eg_core::ListenerRequestFilter::HttpAuthorization {
            target: target.into(),
            path_prefix: config["http"]["path"].as_str().unwrap_or_default().into(),
            allowed_headers: strings(&config["http"]["allowedHeaders"]),
            allowed_response_headers: strings(&config["http"]["allowedResponseHeaders"]),
            body_limit: config["forwardBody"]["maxSize"]
                .as_u64()
                .unwrap_or(0)
                .min(4_194_304) as usize,
        });
    }
    Ok(entries)
}

pub(crate) async fn frontend_validation(
    reader: &Reader<'_>,
    gateway: &Value,
    namespace: &str,
    listener: &Value,
    grants: &Value,
) -> std::result::Result<Option<eg_core::FrontendValidation>, &'static str> {
    if listener["protocol"] != "HTTPS" {
        return Ok(None);
    }
    let config = &gateway["spec"]["tls"]["frontend"];
    let per_port = config["perPort"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["port"] == listener["port"]);
    let validation = per_port
        .and_then(|entry| entry["tls"].get("validation"))
        .unwrap_or(&config["default"]["validation"]);
    if validation.is_null() {
        return Ok(None);
    }
    let mut bundles = Vec::new();
    for reference in validation["caCertificateRefs"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let target_ns = reference["namespace"].as_str().unwrap_or(namespace);
        let group = reference["group"].as_str().unwrap_or("");
        let kind = reference["kind"].as_str().unwrap_or_default();
        let name = reference["name"].as_str().unwrap_or_default();
        if kind != "ClusterTrustBundle"
            && !grant_allows(grants, namespace, "Gateway", target_ns, group, kind, name)
        {
            return Err("RefNotPermitted");
        }
        let pem = crate::gateway_backend_tls::trust_bundle(reader, target_ns, &json!([reference]))
            .await
            .map_err(|reason| {
                if reason == "InvalidKind" {
                    "InvalidCACertificateKind"
                } else {
                    reason
                }
            })?;
        bundles.extend(pem);
    }
    crate::gateway_tls::ca_store(&bundles, false).map_err(|_| "InvalidCACertificateRef")?;
    Ok(Some(eg_core::FrontendValidation {
        ca_pem: bundles,
        allow_insecure_fallback: validation["mode"] == "AllowInsecureFallback",
    }))
}

pub(crate) fn terminates_tls(listener: &Value) -> bool {
    listener["protocol"] == "HTTPS"
        || (listener["protocol"] == "TLS" && listener["tls"]["mode"] == "Terminate")
}

pub(crate) fn protocol_kinds(listener: &Value) -> &'static [&'static str] {
    match listener["protocol"].as_str() {
        Some("HTTP" | "HTTPS") => &["HTTPRoute", "GRPCRoute"],
        Some("TCP") => &["TCPRoute"],
        Some("UDP") => &["UDPRoute"],
        Some("TLS") => &["TLSRoute"],
        _ => &[],
    }
}

pub(crate) fn listener_kinds(listener: &Value) -> Vec<&'static str> {
    let supported = protocol_kinds(listener);
    listener["allowedRoutes"]["kinds"]
        .as_array()
        .filter(|kinds| !kinds.is_empty())
        .map_or_else(
            || supported.to_vec(),
            |kinds| {
                supported
                    .iter()
                    .copied()
                    .filter(|name| {
                        kinds.iter().any(|kind| {
                            kind["kind"] == *name
                                && kind["group"].as_str().unwrap_or(GROUP) == GROUP
                        })
                    })
                    .collect()
            },
        )
}

pub(crate) fn selects_listener(parent: &Value, listener: &Value) -> bool {
    parent["sectionName"].as_str().is_none_or(|name| {
        listener["_listenerSet"]["section"]
            .as_str()
            .or(listener["name"].as_str())
            == Some(name)
    }) && parent["port"]
        .as_u64()
        .is_none_or(|port| listener["port"] == port)
}

pub(crate) fn matches_parent(
    parent: &Value,
    route_ns: &str,
    gateway_ns: &str,
    gateway: &str,
) -> bool {
    parent["name"] == gateway
        && parent["namespace"].as_str().unwrap_or(route_ns) == gateway_ns
        && parent["group"].as_str().unwrap_or(GROUP) == GROUP
        && parent["kind"].as_str().unwrap_or("Gateway") == "Gateway"
}

pub(crate) fn allowed_namespace(
    listener: &Value,
    gateway_ns: &str,
    route_ns: &str,
    namespaces: &Value,
) -> bool {
    let scope = &listener["allowedRoutes"]["namespaces"];
    match scope["from"].as_str().unwrap_or("Same") {
        "Same" => {
            listener["_listenerSet"]["namespace"]
                .as_str()
                .unwrap_or(gateway_ns)
                == route_ns
        }
        "All" => true,
        "Selector" => namespaces["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["metadata"]["name"] == route_ns)
            .is_some_and(|entry| {
                selector_matches(&scope["selector"], &entry["metadata"]["labels"])
            }),
        _ => false,
    }
}
pub(crate) fn selector_matches(selector: &Value, labels: &Value) -> bool {
    selector["matchLabels"]
        .as_object()
        .into_iter()
        .flatten()
        .all(|(key, value)| labels[key] == *value)
        && selector["matchExpressions"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|requirement| {
                let label = &labels[requirement["key"].as_str().unwrap_or_default()];
                let contains = requirement["values"]
                    .as_array()
                    .is_some_and(|values| values.contains(label));
                match requirement["operator"].as_str() {
                    Some("In") => contains,
                    Some("NotIn") => !contains,
                    Some("Exists") => !label.is_null(),
                    Some("DoesNotExist") => label.is_null(),
                    _ => false,
                }
            })
}

fn within(rule: &str, name: &str) -> bool {
    rule == name
        || rule
            .strip_prefix('*')
            .is_some_and(|suffix| name.ends_with(suffix) && name.len() > suffix.len())
}
pub(crate) fn intersect_hosts(listener: &Value, route: &Value) -> Option<Vec<String>> {
    let hosts = route["spec"]["hostnames"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let Some(scope) = listener["hostname"].as_str() else {
        return Some(hosts.into_iter().map(String::from).collect());
    };
    if hosts.is_empty() {
        return Some(vec![scope.into()]);
    }
    let matched = hosts
        .into_iter()
        .filter_map(|name| {
            if within(scope, name) {
                Some(name.into())
            } else if within(name, scope) {
                Some(scope.into())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    (!matched.is_empty()).then_some(matched)
}

pub(crate) fn grant_allows(
    grants: &Value,
    source_namespace: &str,
    source_kind: &str,
    target_namespace: &str,
    target_group: &str,
    target_kind: &str,
    name: &str,
) -> bool {
    if source_namespace == target_namespace {
        return true;
    }
    grants["items"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|grant| {
            grant["metadata"]["namespace"] == target_namespace
                && grant["spec"]["from"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|from| {
                        from["group"] == GROUP
                            && from["kind"] == source_kind
                            && from["namespace"] == source_namespace
                    })
                && grant["spec"]["to"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|to| {
                        to["group"] == target_group
                            && to["kind"] == target_kind
                            && to["name"].as_str().is_none_or(|value| value == name)
                    })
        })
}

pub(crate) struct Certificate {
    cert: Vec<u8>,
    key: Vec<u8>,
}

impl Certificate {
    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(&self.cert);
        hash.update(&self.key);
        hex::encode(hash.finalize())
    }
}

pub(crate) async fn certificate(
    read: &Reader<'_>,
    namespace: &str,
    listener: &Value,
    grants: &Value,
) -> std::result::Result<Certificate, &'static str> {
    let reference = listener["tls"]["certificateRefs"]
        .as_array()
        .and_then(|list| list.first())
        .ok_or("InvalidCertificateRef")?;
    let owner = &listener["_listenerSet"];
    certificate_ref_in(
        read,
        owner["namespace"].as_str().unwrap_or(namespace),
        if owner.is_null() {
            "Gateway"
        } else {
            "ListenerSet"
        },
        reference,
        grants,
    )
    .await
}

async fn certificate_ref_in(
    read: &Reader<'_>,
    namespace: &str,
    source_kind: &str,
    reference: &Value,
    grants: &Value,
) -> std::result::Result<Certificate, &'static str> {
    let name = reference["name"].as_str().ok_or("InvalidCertificateRef")?;
    let target_ns = reference["namespace"].as_str().unwrap_or(namespace);
    if !reference["group"].as_str().unwrap_or("").is_empty()
        || reference["kind"].as_str().unwrap_or("Secret") != "Secret"
    {
        return Err("InvalidCertificateRef");
    }
    if !grant_allows(
        grants,
        namespace,
        source_kind,
        target_ns,
        "",
        "Secret",
        name,
    ) {
        return Err("RefNotPermitted");
    }
    let secret = read
        .get(&format!("/api/v1/namespaces/{target_ns}/secrets/{name}"))
        .await
        .map_err(|_| "InvalidCertificateRef")?;
    let cert = base64::engine::general_purpose::STANDARD
        .decode(secret["data"]["tls.crt"].as_str().unwrap_or_default())
        .map_err(|_| "InvalidCertificateRef")?;
    let key = base64::engine::general_purpose::STANDARD
        .decode(secret["data"]["tls.key"].as_str().unwrap_or_default())
        .map_err(|_| "InvalidCertificateRef")?;
    axum_server::tls_rustls::RustlsConfig::from_pem(cert.clone(), key.clone())
        .await
        .map_err(|_| "InvalidCertificateRef")?;
    Ok(Certificate { cert, key })
}

async fn tls_files(
    read: &Reader<'_>,
    namespace: &str,
    listener: &Value,
    grants: &Value,
) -> Result<(String, String)> {
    let asset = certificate(read, namespace, listener, grants)
        .await
        .map_err(|reason| anyhow::anyhow!("{reason}"))?;
    store_certificate(asset).await
}

pub(crate) async fn gateway_client_certificate(
    read: &Reader<'_>,
    namespace: &str,
    gateway: &Value,
    grants: &Value,
) -> std::result::Result<Option<Certificate>, &'static str> {
    let reference = &gateway["spec"]["tls"]["backend"]["clientCertificateRef"];
    if reference.is_null() {
        return Ok(None);
    }
    certificate_ref_in(read, namespace, "Gateway", reference, grants)
        .await
        .map(Some)
        .map_err(|reason| {
            if reason == "RefNotPermitted" {
                reason
            } else {
                "InvalidClientCertificateRef"
            }
        })
}

async fn gateway_identity(
    read: &Reader<'_>,
    namespace: &str,
    gateway: &Value,
    grants: &Value,
) -> std::result::Result<Option<eg_core::GatewayCertificate>, &'static str> {
    let Some(cert) = gateway_client_certificate(read, namespace, gateway, grants).await? else {
        return Ok(None);
    };
    let (certificate, private_key) = store_certificate(cert)
        .await
        .map_err(|_| "InvalidClientCertificateRef")?;
    Ok(Some(eg_core::GatewayCertificate {
        certificate,
        private_key,
    }))
}

async fn store_certificate(asset: Certificate) -> Result<(String, String)> {
    let dir = PathBuf::from("/runtime/state/certificates");
    tokio::fs::create_dir_all(&dir).await?;
    let digest = asset.fingerprint();
    let cert_file = dir.join(format!("{digest}.crt"));
    let key_file = dir.join(format!("{digest}.key"));
    for (path, content) in [(&cert_file, asset.cert), (&key_file, asset.key)] {
        if !path.exists() {
            use tokio::io::AsyncWriteExt;
            let mut options = tokio::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            options.open(path).await?.write_all(&content).await?;
        }
    }
    Ok((
        cert_file.to_string_lossy().into_owned(),
        key_file.to_string_lossy().into_owned(),
    ))
}

pub(crate) fn condition(kind: &str, accepted: bool, reason: &str, generation: &Value) -> Value {
    json!({"type":kind,"status":if accepted{"True"}else{"False"},"reason":reason,"message":reason,
        "observedGeneration":generation,"lastTransitionTime":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs,true)})
}

pub(crate) fn semantically_same(left: &Value, right: &Value) -> bool {
    fn simplify(value: Value) -> Value {
        match value {
            Value::Array(values) => Value::Array(values.into_iter().map(simplify).collect()),
            Value::Object(values) => Value::Object(
                values
                    .into_iter()
                    .filter(|(key, _)| key != "lastTransitionTime")
                    .map(|(key, value)| (key, simplify(value)))
                    .collect(),
            ),
            value => value,
        }
    }
    simplify(left.clone()) == simplify(right.clone())
}

fn compile_rules(
    snapshot: &mut Snapshot,
    route: &Value,
    order: usize,
    listener: &str,
    hostnames: &[String],
    inventory: Inventory<'_>,
) -> Result<Option<&'static str>> {
    let namespace = route["metadata"]["namespace"].as_str().unwrap_or_default();
    let kind = route["kind"].as_str().unwrap_or("HTTPRoute");
    let mut reason = None;
    for (rule_index, rule) in route["spec"]["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let label = format!("gw-{order:06}-{rule_index:03}-{listener}");
        let backend_timeout = duration_millis(&rule["timeouts"]["backendRequest"])
            .filter(|ms| *ms > 0)
            .unwrap_or(60_000);
        let mut backends = Vec::new();
        for (index, backend) in rule["backendRefs"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let (compiled, problem) = compile_backend(
                snapshot,
                backend,
                &format!("{label}-{index}"),
                namespace,
                kind,
                inventory,
                backend_timeout,
            )?;
            reason = problem.or(reason);
            backends.push(compiled);
        }
        let mut data = json!({"listener":listener,"backends":backends,"grpc":kind=="GRPCRoute",
            "original_hostnames":route["spec"]["hostnames"].as_array().cloned().unwrap_or_default(),
            "timeout_ms":duration_millis(&rule["timeouts"]["request"]).filter(|ms|*ms>0)});
        if rule["retry"].is_object() {
            data["retry"] = json!({
                "attempts":rule["retry"]["attempts"].as_u64().unwrap_or(1),
                "codes":rule["retry"]["codes"].as_array().cloned().unwrap_or_default(),
                "backoff_ms":duration_millis(&rule["retry"]["backoff"]).unwrap_or(0),
            });
        }
        let mut mirrors = Vec::new();
        for (filter_index, filter) in rule["filters"].as_array().into_iter().flatten().enumerate() {
            match filter["type"].as_str() {
                Some("RequestHeaderModifier") => {
                    data["request_headers"] = header_edits(&filter["requestHeaderModifier"])
                }
                Some("ResponseHeaderModifier") => {
                    data["response_headers"] = header_edits(&filter["responseHeaderModifier"])
                }
                Some("RequestRedirect") => {
                    let redirect = &filter["requestRedirect"];
                    data["redirect"] = json!({"scheme":redirect["scheme"],"hostname":redirect["hostname"],
                        "port":redirect["port"],"status_code":redirect["statusCode"],"path":path_edit(&redirect["path"])});
                }
                Some("URLRewrite") => {
                    let rewrite = &filter["urlRewrite"];
                    data["rewrite"] =
                        json!({"hostname":rewrite["hostname"],"path":path_edit(&rewrite["path"])});
                }
                Some("RequestMirror") => {
                    let mirror = &filter["requestMirror"];
                    let (backend, problem) = compile_backend(
                        snapshot,
                        &mirror["backendRef"],
                        &format!("{label}-mirror-{filter_index}"),
                        namespace,
                        kind,
                        inventory,
                        backend_timeout,
                    )?;
                    reason = problem.or(reason);
                    let (numerator, denominator) = if let Some(percent) = mirror["percent"].as_u64()
                    {
                        (percent, 100)
                    } else {
                        (
                            mirror["fraction"]["numerator"].as_u64().unwrap_or(1),
                            mirror["fraction"]["denominator"].as_u64().unwrap_or(1),
                        )
                    };
                    mirrors.push(
                        json!({"backend":backend,"numerator":numerator,"denominator":denominator}),
                    );
                }
                Some("CORS") => {
                    let cors = &filter["cors"];
                    data["cors"] = json!({
                        "origins":cors["allowOrigins"].as_array().cloned().unwrap_or_default(),
                        "methods":cors["allowMethods"].as_array().cloned().unwrap_or_default(),
                        "headers":cors["allowHeaders"].as_array().cloned().unwrap_or_default(),
                        "expose":cors["exposeHeaders"].as_array().cloned().unwrap_or_default(),
                        "credentials":cors["allowCredentials"].as_bool().unwrap_or(false),
                        "max_age":cors["maxAge"],
                    });
                }
                _ => {}
            }
        }
        data["mirrors"] = json!(mirrors);
        let default_match = vec![json!({})];
        for (match_index, predicate) in rule["matches"]
            .as_array()
            .unwrap_or(&default_match)
            .iter()
            .enumerate()
        {
            if kind == "GRPCRoute" && predicate["method"]["type"] == "RegularExpression" {
                continue;
            }
            let path_type = match predicate["path"]["type"].as_str().unwrap_or("PathPrefix") {
                "Exact" => "exact",
                "PathPrefix" => "segment_prefix",
                _ => continue,
            };
            data["headers"] = json!(exact(&predicate["headers"], true));
            data["query"] = json!(exact(&predicate["queryParams"], false));
            let mut prefix = predicate["path"]["value"]
                .as_str()
                .unwrap_or("/")
                .to_owned();
            let mut path_type = path_type;
            if kind == "GRPCRoute"
                && let Some(service) = predicate["method"]["service"].as_str()
            {
                prefix = format!("/{service}");
                if let Some(method) = predicate["method"]["method"].as_str() {
                    prefix.push('/');
                    prefix.push_str(method);
                    path_type = "exact";
                }
            }
            snapshot.routes.push(serde_json::from_value(json!({
                "name":format!("{label}-{match_index:03}"),
                "prefix":prefix,
                "methods":[predicate["method"].as_str().unwrap_or("*")],
                "path_match":path_type,"hostnames":hostnames,"gateway":data,"require_token":false,
            }))?);
        }
    }
    Ok(reason)
}

fn compile_backend(
    snapshot: &mut Snapshot,
    backend: &Value,
    target_name: &str,
    namespace: &str,
    kind: &str,
    inventory: Inventory<'_>,
    backend_timeout: u64,
) -> Result<(Value, Option<&'static str>)> {
    let mut reason = None;
    let target_ns = backend["namespace"].as_str().unwrap_or(namespace);
    let name = backend["name"].as_str().unwrap_or_default();
    let weight = backend["weight"].as_u64().unwrap_or(1);
    let port = backend["port"].as_u64();
    let service = inventory.services["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|service| {
            service["metadata"]["namespace"] == target_ns && service["metadata"]["name"] == name
        });
    let mut endpoints = Vec::new();
    let target = if !backend["group"].as_str().unwrap_or("").is_empty()
        || backend["kind"].as_str().unwrap_or("Service") != "Service"
    {
        reason = Some("InvalidKind");
        None
    } else if !grant_allows(
        inventory.grants,
        namespace,
        kind,
        target_ns,
        "",
        "Service",
        name,
    ) {
        reason = Some("RefNotPermitted");
        None
    } else if let Some(service) = service
        && let Some(service_port) = service["spec"]["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| {
                port.is_some()
                    && entry["port"].as_u64() == port
                    && entry["protocol"].as_str().unwrap_or("TCP")
                        == if kind == "UDPRoute" { "UDP" } else { "TCP" }
            })
        && let Some(port) = port
    {
        let target = target_name.to_owned();
        let h2c = service_port["appProtocol"] == "kubernetes.io/h2c";
        let headless = service["spec"]["clusterIP"] == "None";
        let mut addresses = headless_endpoints(inventory.endpoints, target_ns, name, service_port);
        if !headless {
            addresses.clear();
        }
        let mut settings = if addresses.is_empty() {
            let address = service["spec"]["clusterIP"]
                .as_str()
                .and_then(|ip| ip.parse().ok())
                .and_then(|ip| {
                    u16::try_from(port)
                        .ok()
                        .map(|port| std::net::SocketAddr::new(ip, port))
                });
            vec![(
                target.clone(),
                format!("http://{name}.{target_ns}.svc:{port}"),
                address,
            )]
        } else {
            addresses
                .into_iter()
                .enumerate()
                .map(|(index, address)| {
                    (
                        format!("{target}-{index}"),
                        format!("http://{address}"),
                        Some(address),
                    )
                })
                .collect()
        };
        let group_size = settings.len();
        for (key, url, address) in settings.drain(..) {
            let tls = if matches!(
                kind,
                "HTTPRoute" | "GRPCRoute" | "TLSRoute" | "Gateway" | "ListenerSet"
            ) {
                inventory.tls.config(
                    service,
                    service_port,
                    address,
                    inventory.client_identity.ok().flatten(),
                )
            } else {
                Ok(None)
            };
            if let Ok(tls) = tls
                && (tls.is_none() || inventory.client_identity.is_ok())
            {
                let url = tls.as_ref().map_or(url, |settings| {
                    format!("https://{}:{}", settings.hostname, settings.address.port())
                });
                snapshot.targets.insert(
                    key.clone(),
                    serde_json::from_value(json!({
                        "kind":"service","url":url,"timeout_ms":backend_timeout,
                        "http2_prior_knowledge":h2c && tls.is_none(),"upstream_tls":tls
                    }))?,
                );
                if headless && key != target {
                    endpoints.push(key);
                }
            }
        }
        if group_size == 1 && snapshot.targets.contains_key(&target) {
            Some(target)
        } else {
            None
        }
    } else {
        reason = Some("BackendNotFound");
        None
    };
    let mut compiled = json!({"target":target,"endpoints":endpoints,"weight":weight});
    for filter in backend["filters"].as_array().into_iter().flatten() {
        match filter["type"].as_str() {
            Some("RequestHeaderModifier") => {
                compiled["request_headers"] = header_edits(&filter["requestHeaderModifier"]);
            }
            Some("URLRewrite") => {
                let rewrite = &filter["urlRewrite"];
                compiled["rewrite"] = json!({
                    "hostname":rewrite["hostname"],"path":path_edit(&rewrite["path"])
                });
            }
            _ => {}
        }
    }
    Ok((compiled, reason))
}

fn duration_millis(value: &Value) -> Option<u64> {
    let mut input = value.as_str()?;
    let mut milliseconds = 0u64;
    while !input.is_empty() {
        let length = input.bytes().take_while(u8::is_ascii_digit).count();
        let amount: u64 = input[..length].parse().ok()?;
        input = &input[length..];
        let (unit, multiplier) = [("ms", 1), ("s", 1_000), ("m", 60_000), ("h", 3_600_000)]
            .into_iter()
            .find(|(unit, _)| input.starts_with(unit))?;
        milliseconds = milliseconds.checked_add(amount.checked_mul(multiplier)?)?;
        input = &input[unit.len()..];
    }
    Some(milliseconds)
}

fn headless_endpoints(
    slices: &Value,
    namespace: &str,
    service: &str,
    service_port: &Value,
) -> BTreeSet<std::net::SocketAddr> {
    let mut addresses = BTreeSet::new();
    let port_name = service_port["name"].as_str().unwrap_or_default();
    for slice in slices["items"].as_array().into_iter().flatten() {
        if slice["metadata"]["namespace"] != namespace
            || slice["metadata"]["labels"]["kubernetes.io/service-name"] != service
        {
            continue;
        }
        let Some(port) = slice["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| {
                entry["name"].as_str().unwrap_or_default() == port_name
                    && entry["protocol"].as_str().unwrap_or("TCP")
                        == service_port["protocol"].as_str().unwrap_or("TCP")
            })
            .and_then(|entry| u16::try_from(entry["port"].as_u64()?).ok())
        else {
            continue;
        };
        for endpoint in slice["endpoints"].as_array().into_iter().flatten() {
            if endpoint["conditions"]["ready"] == false
                || endpoint["conditions"]["terminating"] == true
            {
                continue;
            }
            for ip in endpoint["addresses"].as_array().into_iter().flatten() {
                if let Some(addr) = ip.as_str().and_then(|value| value.parse().ok()) {
                    addresses.insert(std::net::SocketAddr::new(addr, port));
                }
            }
        }
    }
    addresses
}
fn header_edits(filter: &Value) -> Value {
    json!({"add":exact(&filter["add"],true),"set":exact(&filter["set"],true),
        "remove":filter.get("remove").cloned().unwrap_or(json!([]))})
}
fn exact(list: &Value, lower: bool) -> BTreeMap<String, String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry["name"].as_str()?;
            let value = entry["value"].as_str()?;
            let kind = entry["type"].as_str().unwrap_or("Exact");
            (kind == "Exact").then(|| {
                (
                    if lower {
                        name.to_ascii_lowercase()
                    } else {
                        name.into()
                    },
                    value.into(),
                )
            })
        })
        .collect()
}
fn path_edit(value: &Value) -> Value {
    match value["type"].as_str() {
        Some("ReplaceFullPath") => json!({"type":"full","value":value["replaceFullPath"]}),
        Some("ReplacePrefixMatch") => json!({"type":"prefix","value":value["replacePrefixMatch"]}),
        _ => Value::Null,
    }
}
