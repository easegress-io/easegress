// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::gateway_managed::{self, Reader};
use crate::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const API: &str = "/apis/gateway.networking.k8s.io/v1";

pub struct Fleet {
    pub controller_name: String,
    pub image: String,
    pub account: String,
}

struct Kube {
    client: reqwest::Client,
    base: String,
    account_dir: PathBuf,
}

impl Kube {
    async fn in_cluster() -> Result<Self> {
        let account_dir = PathBuf::from("/var/run/secrets/kubernetes.io/serviceaccount");
        let ca =
            reqwest::Certificate::from_pem(&tokio::fs::read(account_dir.join("ca.crt")).await?)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(ca)
            .timeout(Duration::from_secs(8))
            .build()?;
        Ok(Self {
            client,
            base: "https://kubernetes.default.svc".into(),
            account_dir,
        })
    }
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<(&str, Value)>,
    ) -> Result<Value> {
        let token = tokio::fs::read_to_string(self.account_dir.join("token")).await?;
        let mut builder = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token.trim());
        if let Some((kind, body)) = body {
            builder = builder.header("content-type", kind).json(&body);
        }
        let response = builder.send().await?;
        if !response.status().is_success() {
            anyhow::bail!("Kubernetes {path}: {}", response.status());
        }
        Ok(response.json().await?)
    }
    async fn get(&self, path: &str) -> Result<Value> {
        self.send(reqwest::Method::GET, path, None).await
    }
    async fn apply(&self, path: &str, body: Value) -> Result<Value> {
        self.send(
            reqwest::Method::PATCH,
            &format!("{path}?fieldManager=easegress-fleet"),
            Some(("application/apply-patch+yaml", body)),
        )
        .await
    }
    async fn status(&self, path: &str, resource: &Value, mut status: Value) -> Result<()> {
        if resource["spec"]["gatewayClassName"].is_string()
            && let Some(conditions) = status["conditions"].as_array_mut()
        {
            conditions.retain(|entry| entry["type"] != "InsecureFrontendValidationMode");
            let frontend = &resource["spec"]["tls"]["frontend"];
            let mode = |value: &Value| value["mode"] == "AllowInsecureFallback";
            if mode(&frontend["default"]["validation"])
                || frontend["perPort"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|entry| mode(&entry["tls"]["validation"]))
            {
                conditions.push(condition(
                    "InsecureFrontendValidationMode", true, "ConfigurationChanged",
                    "Gateway allows connections without successful frontend client certificate validation",
                    resource,
                ));
            }
        }
        merge_condition_times(&mut status, &resource["status"]);
        if status == resource["status"] {
            return Ok(());
        }
        self.send(
            reqwest::Method::PATCH,
            &format!("{path}/status"),
            Some((
                "application/merge-patch+json",
                json!({
                    "metadata":{"resourceVersion":resource["metadata"]["resourceVersion"]},
                    "status":status
                }),
            )),
        )
        .await?;
        Ok(())
    }
}

pub async fn run(fleet: Fleet) -> Result<()> {
    let kube = Kube::in_cluster().await?;
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {_=interval.tick()=>{}, result=tokio::signal::ctrl_c()=>{result?;break;}}
        if let Err(error) = reconcile(&kube, &fleet).await {
            tracing::warn!(%error,"Gateway fleet reconciliation");
        }
    }
    Ok(())
}

async fn reconcile(kube: &Kube, fleet: &Fleet) -> Result<()> {
    let class_path = format!("{API}/gatewayclasses");
    let gateway_path = format!("{API}/gateways");
    let grant_path = format!("{API}/referencegrants");
    let token = tokio::fs::read_to_string(kube.account_dir.join("token")).await?;
    let reader = Reader {
        client: &kube.client,
        url: &kube.base,
        token: token.trim(),
    };
    let (classes, gateways, routes, grants, namespaces, services, tls, listener_sets) = tokio::try_join!(
        kube.get(&class_path),
        kube.get(&gateway_path),
        reader.gateway_routes(),
        kube.get(&grant_path),
        kube.get("/api/v1/namespaces"),
        kube.get("/api/v1/services"),
        crate::gateway_backend_tls::Policies::read(&reader),
        reader.get_optional(crate::gateway_listeners::LIST),
    )?;
    let mut owned = std::collections::BTreeSet::new();
    for class in classes["items"].as_array().into_iter().flatten() {
        if class["spec"]["controllerName"] != fleet.controller_name {
            continue;
        }
        let Some(name) = class["metadata"]["name"].as_str() else {
            continue;
        };
        let accepted = class["spec"]["parametersRef"].is_null();
        let class_status = json!({
            "conditions":merged_conditions(&class["status"]["conditions"],vec![
                condition("Accepted",accepted,if accepted{"Accepted"}else{"InvalidParameters"},"Easegress GatewayClass parameters",class),
                condition("SupportedVersion",true,"SupportedVersion","Gateway API v1 is supported",class)
            ]),
        });
        kube.status(&format!("{class_path}/{name}"), class, class_status)
            .await?;
        if accepted {
            owned.insert(name);
        }
    }
    let resources = Resources {
        routes,
        grants,
        namespaces,
        services,
        tls,
        listener_sets,
        reader,
    };
    for gateway in gateways["items"].as_array().into_iter().flatten() {
        if gateway["spec"]["gatewayClassName"]
            .as_str()
            .is_some_and(|class| owned.contains(class))
            && gateway["metadata"]["deletionTimestamp"].is_null()
            && let Err(error) = reconcile_gateway(kube, fleet, gateway, &resources).await
        {
            tracing::warn!(gateway=?gateway["metadata"]["name"],%error,"Gateway reconciliation");
        }
    }
    Ok(())
}

struct Resources<'a> {
    routes: Value,
    grants: Value,
    namespaces: Value,
    services: Value,
    tls: crate::gateway_backend_tls::Policies,
    listener_sets: Value,
    reader: Reader<'a>,
}

async fn reconcile_gateway(
    kube: &Kube,
    fleet: &Fleet,
    gateway: &Value,
    resources: &Resources<'_>,
) -> Result<()> {
    let name = gateway["metadata"]["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Gateway name"))?;
    let namespace = gateway["metadata"]["namespace"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Gateway namespace"))?;
    let uid = gateway["metadata"]["uid"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing Gateway UID"))?;
    let uid_hash = hex::encode(Sha256::digest(uid.as_bytes()));
    let workload = format!("eg-gw-{}", &uid_hash[..14]);
    let match_labels =
        json!({"app.kubernetes.io/name":"easegress-gateway","easegress.io/gateway":workload});
    let infrastructure = &gateway["spec"]["infrastructure"];
    let mut labels = infrastructure["labels"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    labels.extend(match_labels.as_object().unwrap().clone());
    // Gateway names may be DNS subdomains up to 253 bytes, while label values
    // are limited to 63. The UID-derived suffix also avoids truncation collisions.
    let gateway_label = if name.len() <= 63 {
        name.to_owned()
    } else {
        format!(
            "{}-{}",
            name[..48].trim_end_matches(['-', '.']),
            &uid_hash[..14]
        )
    };
    labels.insert(
        "gateway.networking.k8s.io/gateway-name".into(),
        json!(gateway_label),
    );
    let annotations = infrastructure["annotations"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let layout = crate::gateway_listeners::Layout::resolve(
        gateway,
        &resources.listener_sets,
        &resources.namespaces,
    );
    let gateway = &layout.gateway;
    let (mut listeners, active_ports) = listener_status(gateway, namespace, name, resources).await;
    let identity = gateway_managed::gateway_client_certificate(
        &resources.reader,
        namespace,
        gateway,
        &resources.grants,
    )
    .await;
    gateway_managed::reconcile_route_status(
        gateway,
        namespace,
        name,
        &resources.reader,
        &fleet.controller_name,
        gateway_managed::Inventory {
            routes: &resources.routes,
            services: &resources.services,
            namespaces: &resources.namespaces,
            grants: &resources.grants,
            endpoints: &Value::Null,
            tls: &resources.tls,
            client_identity: identity.as_ref().map(|_| None).map_err(|reason| *reason),
        },
    )
    .await?;
    let port_list: Vec<_> = ports(gateway)
        .into_iter()
        .filter(|(port, udp, _)| active_ports.contains_key(&(*port, *udp)))
        .collect();
    let path = format!("{API}/namespaces/{namespace}/gateways/{name}");
    if !infrastructure["parametersRef"].is_null() {
        return address_error(kube, &path, gateway, listeners, false, "InvalidParameters").await;
    }
    let addresses = match requested_addresses(gateway) {
        Ok(addresses) => addresses,
        Err((accepted, reason)) => {
            return address_error(kube, &path, gateway, listeners, accepted, reason).await;
        }
    };
    if port_list.is_empty() {
        let attached_sets = layout
            .status(&resources.reader, &mut listeners, false)
            .await?;
        preserve_listener_conditions(gateway, &mut listeners);
        let status = json!({"conditions":merged_conditions(&gateway["status"]["conditions"],vec![
            condition("Accepted",false,"ListenersNotValid","no supported listener",gateway),
            condition("Programmed",false,"Invalid","data plane is not programmed",gateway)
        ]),"listeners":listeners,"addresses":[],"attachedListenerSets":attached_sets});
        if gateway["status"]["addresses"]
            .as_array()
            .is_some_and(|list| !list.is_empty())
        {
            for owned_path in [
                format!("/api/v1/namespaces/{namespace}/services/{workload}"),
                format!("/apis/apps/v1/namespaces/{namespace}/deployments/{workload}"),
            ] {
                kube.send(reqwest::Method::DELETE, &owned_path, None)
                    .await
                    .ok();
            }
        }
        return kube.status(&path, gateway, status).await;
    }
    let ports: Vec<_> = port_list.iter().map(|(port, udp, bind)| {
        let protocol = if *udp { "UDP" } else { "TCP" };
        json!({"name":format!("p{port}-{}",protocol.to_ascii_lowercase()),"port":port,"protocol":protocol,"targetPort":bind})
    }).collect();
    let readiness = port_list
        .iter()
        .find(|(_, udp, _)| !udp)
        .map(|(_, _, bind)| json!({"tcpSocket":{"port":bind},"periodSeconds":1}));
    let owner = json!([{"apiVersion":"gateway.networking.k8s.io/v1","kind":"Gateway","name":name,"uid":uid,"controller":true}]);
    let template_hash = hex::encode(Sha256::digest(serde_json::to_vec(&(
        &gateway["spec"],
        identity
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|cert| cert.fingerprint()),
        active_ports.into_iter().collect::<Vec<_>>(),
    ))?));
    let mut service_spec = json!({"selector":match_labels,"ports":ports});
    if let Some(ip) = addresses.first() {
        service_spec["clusterIP"] = json!(ip);
        service_spec["clusterIPs"] = json!(addresses);
        service_spec["ipFamilies"] = json!(
            addresses
                .iter()
                .map(|ip| { if ip.is_ipv4() { "IPv4" } else { "IPv6" } })
                .collect::<Vec<_>>()
        );
        if addresses.len() == 2 {
            service_spec["ipFamilyPolicy"] = json!("RequireDualStack");
        }
    }
    let mut pod_annotations = annotations.clone();
    pod_annotations.insert("easegress.io/spec".into(), json!(template_hash));
    let service = kube.apply(&format!("/api/v1/namespaces/{namespace}/services/{workload}"),json!({
        "apiVersion":"v1","kind":"Service","metadata":{"name":workload,"namespace":namespace,"ownerReferences":owner,"labels":labels,"annotations":annotations},
        "spec":service_spec,
    })).await;
    let service = match service {
        Ok(service) => service,
        Err(error) if !addresses.is_empty() => {
            tracing::warn!(%error,%namespace,%name,"Gateway static ClusterIP unavailable");
            return address_error(kube, &path, gateway, listeners, true, "AddressNotUsable").await;
        }
        Err(error) => return Err(error),
    };
    let deployment=kube.apply(&format!("/apis/apps/v1/namespaces/{namespace}/deployments/{workload}"),json!({
        "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":workload,"namespace":namespace,"ownerReferences":owner,"labels":labels,"annotations":annotations},
        "spec":{"replicas":2,"minReadySeconds":2,"strategy":{"rollingUpdate":{"maxUnavailable":0,"maxSurge":1}},
            "selector":{"matchLabels":match_labels},
            "template":{"metadata":{"labels":labels,"annotations":pod_annotations},
                "spec":{"serviceAccountName":fleet.account,
                    "securityContext":{"runAsUser":65532,"runAsGroup":65532,"fsGroup":65532},
                    "topologySpreadConstraints":[{"maxSkew":1,"topologyKey":"kubernetes.io/hostname","whenUnsatisfiable":"DoNotSchedule","labelSelector":{"matchLabels":match_labels},"matchLabelKeys":["pod-template-hash"]}],
                    "containers":[{"name":"easegress","image":fleet.image,"imagePullPolicy":"IfNotPresent",
                        "args":["up","--data-dir","/runtime/state","--kubernetes-gateway",format!("{namespace}/{name}")],
                        "env":[{"name":"EASEGRESS_MANAGED_GATEWAY","value":fleet.controller_name}],
                        "volumeMounts":[{"mountPath":"/runtime","name":"runtime"}],
                        "readinessProbe":readiness,
                        "resources":{"requests":{"cpu":"25m","memory":"32Mi"}}
                    }],"volumes":[{"name":"runtime","emptyDir":{}}]}}}
    })).await?;
    let ip = service["spec"]["clusterIP"]
        .as_str()
        .filter(|ip| !ip.is_empty() && *ip != "None");
    let programmed = ip.is_some()
        && deployment["status"]["updatedReplicas"]
            .as_i64()
            .unwrap_or(0)
            == 2
        && deployment["status"]["availableReplicas"]
            .as_i64()
            .unwrap_or(0)
            == 2
        && deployment["status"]["observedGeneration"] == deployment["metadata"]["generation"];
    let mut invalid = false;
    for listener in &mut listeners {
        if let Some(conditions) = listener["conditions"].as_array_mut() {
            let valid = conditions
                .iter()
                .all(|condition| condition["status"] == "True");
            invalid |= !valid;
            conditions.push(condition(
                "Programmed",
                valid && programmed,
                if valid && programmed {
                    "Programmed"
                } else {
                    "Pending"
                },
                "listener readiness",
                gateway,
            ));
        }
    }
    let attached_sets = layout
        .status(&resources.reader, &mut listeners, programmed)
        .await?;
    preserve_listener_conditions(gateway, &mut listeners);
    let addresses = service["spec"]["clusterIPs"]
        .as_array()
        .map(|ips| ips.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_else(|| ip.into_iter().collect());
    let refs = identity.as_ref().err().copied();
    let status = json!({
        "addresses":addresses.into_iter().map(|ip| {
            let mut address=json!({"type":"IPAddress","value":ip});
            if gateway["spec"]["addresses"].as_array().into_iter().flatten().any(|desired|
                desired["routability"]=="Cluster" && desired["value"].as_str().is_none_or(|value|value==ip)) {
                address["routability"]=json!("Cluster");
            }
            address
        }).collect::<Vec<_>>(),
        "conditions":merged_conditions(&gateway["status"]["conditions"],vec![
            condition("Accepted",true,if invalid{"ListenersNotValid"}else{"Accepted"},"Easegress Gateway listeners",gateway),
            condition("Programmed",programmed,if programmed{"Programmed"}else{"Pending"},"Easegress data plane readiness",gateway),
            condition("ResolvedRefs",refs.is_none(),refs.unwrap_or("ResolvedRefs"),"Gateway certificate references",gateway)
        ]),
        "listeners":listeners,"attachedListenerSets":attached_sets,
    });
    kube.status(&path, gateway, status).await
}

fn requested_addresses(
    gateway: &Value,
) -> std::result::Result<Vec<std::net::IpAddr>, (bool, &'static str)> {
    let mut addresses = Vec::<std::net::IpAddr>::new();
    for address in gateway["spec"]["addresses"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if address["type"].as_str().unwrap_or("IPAddress") != "IPAddress"
            || !matches!(address["routability"].as_str(), None | Some("" | "Cluster"))
        {
            return Err((false, "UnsupportedAddress"));
        }
        if let Some(value) = address["value"].as_str().filter(|value| !value.is_empty()) {
            addresses.push(value.parse().map_err(|_| (true, "AddressNotUsable"))?);
        }
    }
    if addresses.len() > 2
        || addresses
            .windows(2)
            .any(|pair| pair[0].is_ipv4() == pair[1].is_ipv4())
    {
        return Err((true, "AddressNotUsable"));
    }
    Ok(addresses)
}

async fn address_error(
    kube: &Kube,
    path: &str,
    gateway: &Value,
    mut listeners: Vec<Value>,
    accepted: bool,
    reason: &str,
) -> Result<()> {
    for listener in &mut listeners {
        let conditions = listener["conditions"].as_array_mut().unwrap();
        conditions.retain(|entry| entry["type"] != "Programmed");
        conditions.push(condition(
            "Programmed",
            false,
            reason,
            "Gateway address unavailable",
            gateway,
        ));
    }
    preserve_listener_conditions(gateway, &mut listeners);
    let conditions = merged_conditions(
        &gateway["status"]["conditions"],
        vec![
            condition(
                "Accepted",
                accepted,
                if accepted { "Accepted" } else { reason },
                "Easegress Gateway addresses",
                gateway,
            ),
            condition(
                "Programmed",
                false,
                reason,
                "Gateway address unavailable",
                gateway,
            ),
        ],
    );
    kube.status(
        path,
        gateway,
        json!({"conditions":conditions,"listeners":listeners,"addresses":[]}),
    )
    .await
}

fn preserve_listener_conditions(gateway: &Value, listeners: &mut [Value]) {
    for listener in listeners {
        let previous = gateway["status"]["listeners"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|status| status["name"] == listener["name"]);
        if let Some(previous) = previous
            && let Some(current) = listener["conditions"].as_array_mut()
        {
            *current = merged_conditions(&previous["conditions"], std::mem::take(current));
        }
    }
}

pub(crate) fn ports(gateway: &Value) -> Vec<(u16, bool, u16)> {
    let ports: std::collections::BTreeSet<_> = gateway["spec"]["listeners"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|listener| !gateway_managed::protocol_kinds(listener).is_empty())
        .filter_map(|listener| {
            let port = u16::try_from(listener["port"].as_u64()?).ok()?;
            Some((port, listener["protocol"] == "UDP"))
        })
        .collect();
    ports
        .into_iter()
        .enumerate()
        .map(|(index, (port, udp))| (port, udp, 20000 + index as u16))
        .collect()
}

async fn listener_status(
    gateway: &Value,
    namespace: &str,
    name: &str,
    resources: &Resources<'_>,
) -> (Vec<Value>, BTreeMap<(u16, bool), Vec<String>>) {
    let mut states = Vec::new();
    let mut active = BTreeMap::<(u16, bool), Vec<String>>::new();
    for listener in gateway["spec"]["listeners"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let protocol_kinds = gateway_managed::protocol_kinds(listener);
        let supported = !protocol_kinds.is_empty();
        let allowed_kinds = gateway_managed::listener_kinds(listener);
        let kinds: Vec<_> = allowed_kinds
            .iter()
            .map(|kind| json!({"group":"gateway.networking.k8s.io","kind":kind}))
            .collect();
        let kind_error = listener["allowedRoutes"]["kinds"]
            .as_array()
            .is_some_and(|list| {
                list.iter().any(|kind| {
                    !kind["kind"]
                        .as_str()
                        .is_some_and(|name| protocol_kinds.contains(&name))
                        || kind["group"]
                            .as_str()
                            .is_some_and(|group| group != "gateway.networking.k8s.io")
                })
            });
        let certificate = if gateway_managed::terminates_tls(listener) {
            gateway_managed::certificate(&resources.reader, namespace, listener, &resources.grants)
                .await
                .map(|cert| cert.fingerprint())
        } else {
            Ok(String::new())
        };
        let frontend = gateway_managed::frontend_validation(
            &resources.reader,
            gateway,
            namespace,
            listener,
            &resources.grants,
        )
        .await;
        let filter_error = gateway_managed::listener_filters(
            &mut Snapshot::empty(),
            listener,
            namespace,
            gateway_managed::Inventory {
                routes: &resources.routes,
                services: &resources.services,
                namespaces: &resources.namespaces,
                grants: &resources.grants,
                endpoints: &Value::Null,
                tls: &resources.tls,
                client_identity: Ok(None),
            },
        )
        .err();
        let ca_error = frontend.as_ref().err().copied();
        let resolved = if let Some(reason) = ca_error.or(filter_error) {
            Err(reason)
        } else if kind_error {
            Err("InvalidRouteKinds")
        } else {
            certificate.as_ref().map(|_| ()).map_err(|reason| *reason)
        };
        let certificate_error = certificate.as_ref().err().copied();
        if let Ok(mut fingerprint) = certificate
            && frontend.is_ok()
            && !allowed_kinds.is_empty()
            && let Some(port) = listener["port"]
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
        {
            if let Ok(Some(config)) = frontend {
                fingerprint.push_str(&hex::encode(Sha256::digest(
                    serde_json::to_vec(&config).unwrap_or_default(),
                )));
            }
            active
                .entry((port, listener["protocol"] == "UDP"))
                .or_default()
                .push(fingerprint);
        }
        let attached = resources.routes["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|route| {
                let route_ns = route["metadata"]["namespace"].as_str().unwrap_or_default();
                route["kind"]
                    .as_str()
                    .is_some_and(|kind| allowed_kinds.contains(&kind))
                    && gateway_managed::allowed_namespace(
                        listener,
                        namespace,
                        route_ns,
                        &resources.namespaces,
                    )
                    && gateway_managed::intersect_hosts(listener, route).is_some()
                    && route["spec"]["parentRefs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|parent| {
                            crate::gateway_listeners::matching_parent(
                                parent, route_ns, namespace, name, listener,
                            ) && gateway_managed::selects_listener(parent, listener)
                        })
            })
            .count();
        states.push(json!({"name":listener["name"],"supportedKinds":kinds,"attachedRoutes":attached,
            "conditions":[
                condition("Accepted",supported&&ca_error.is_none()&&certificate_error.is_none(),
                    if ca_error.is_some(){"NoValidCACertificate"}else if let Some(reason)=certificate_error{reason}else if supported{"Accepted"}else{"UnsupportedProtocol"},
                    "listener protocol and validation",gateway),
                condition("ResolvedRefs",resolved.is_ok(),resolved.err().unwrap_or("ResolvedRefs"),"listener references",gateway)
            ]}));
    }
    if active.is_empty() {
        for listener in &mut states {
            listener["conditions"]
                .as_array_mut()
                .unwrap()
                .push(condition(
                    "Programmed",
                    false,
                    "Invalid",
                    "no programmable listener",
                    gateway,
                ));
        }
    }
    (states, active)
}

fn condition(kind: &str, value: bool, reason: &str, message: &str, resource: &Value) -> Value {
    json!({"type":kind,"status":if value{"True"}else{"False"},"reason":reason,"message":message,
        "observedGeneration":resource["metadata"]["generation"],"lastTransitionTime":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs,true)})
}
fn merged_conditions(previous: &Value, mut current: Vec<Value>) -> Vec<Value> {
    for entry in previous.as_array().into_iter().flatten() {
        if !current.iter().any(|item| item["type"] == entry["type"]) {
            current.push(entry.clone());
        }
    }
    current
}
fn merge_condition_times(current: &mut Value, previous: &Value) {
    if let Some(conditions) = current["conditions"].as_array_mut() {
        for condition in conditions {
            if let Some(entry) = previous["conditions"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|old| {
                    old["type"] == condition["type"] && old["status"] == condition["status"]
                })
            {
                condition["lastTransitionTime"] = entry["lastTransitionTime"].clone();
            }
        }
    }
    if let Some(listeners) = current["listeners"].as_array_mut() {
        for listener in listeners {
            if let Some(old) = previous["listeners"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|old| old["name"] == listener["name"])
            {
                merge_condition_times(listener, old);
            }
        }
    }
}
