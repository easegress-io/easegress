use crate::*;
use std::collections::BTreeMap;

const GROUP: &str = "gateway.networking.k8s.io";
const API: &str = "/apis/gateway.networking.k8s.io/v1";
const CONTROLLER: &str = "easegress.io/gateway-controller";

pub struct GatewayApi {
    pub namespace: String,
    pub name: String,
    pub api: String,
    pub token_path: PathBuf,
    pub ca_path: PathBuf,
}

impl GatewayApi {
    async fn client(&self) -> Result<(reqwest::Client, String)> {
        let ca = reqwest::Certificate::from_pem(&tokio::fs::read(&self.ca_path).await?)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(ca)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?;
        let token = tokio::fs::read_to_string(&self.token_path).await?;
        Ok((client, token.trim().into()))
    }

    pub async fn fetch(&self) -> Result<Snapshot> {
        let (client, token) = self.client().await?;
        let read = async |path: String| {
            let response = client
                .get(format!("{}{path}", self.api))
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?;
            Ok::<Value, anyhow::Error>(response.json().await?)
        };
        let path = format!("{API}/namespaces/{}", self.namespace);
        let gateway = read(format!("{path}/gateways/{}", self.name)).await?;
        let class = gateway["spec"]["gatewayClassName"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Gateway class is absent"))?;
        let gateway_class = read(format!("{API}/gatewayclasses/{class}")).await?;
        let managed_controller = std::env::var("EASEGRESS_MANAGED_GATEWAY").ok();
        ensure!(
            gateway_class["spec"]["controllerName"]
                == managed_controller.as_deref().unwrap_or(CONTROLLER),
            "GatewayClass belongs to another controller"
        );
        if managed_controller.is_some() {
            return crate::gateway_managed::fetch(
                &gateway,
                &self.namespace,
                &self.name,
                &client,
                &self.api,
                &token,
            )
            .await;
        }
        let routes = read(format!("{path}/httproutes")).await?;
        let services = read(format!("/api/v1/namespaces/{}/services", self.namespace)).await?;
        let mut converted = Snapshot::empty();
        converted.description = format!("Gateway {}/{}", self.namespace, self.name);
        let allowed = services["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|service| {
                Some((
                    service["metadata"]["name"].as_str()?,
                    service["spec"]["ports"].as_array()?,
                ))
            })
            .collect::<BTreeMap<_, _>>();
        let listeners = gateway["spec"]["listeners"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Gateway listeners are absent"))?;
        let mut route_states = vec![];
        for route in routes["items"].as_array().into_iter().flatten() {
            let name = route["metadata"]["name"].as_str().unwrap_or_default();
            let mut parents = vec![];
            for parent in route["spec"]["parentRefs"].as_array().into_iter().flatten() {
                if !is_parent(parent, &self.namespace, &self.name) {
                    continue;
                }
                let result =
                    compile_parent(&self.namespace, name, route, parent, listeners, &allowed);
                let (accepted, resolved, reason, message) = match result {
                    Ok(snapshot) => {
                        converted.targets.extend(snapshot.targets);
                        converted.routes.extend(snapshot.routes);
                        (true, true, "Accepted", "HTTPRoute compiled".to_owned())
                    }
                    Err(error) => {
                        let reason = if error.to_string().contains("backend") {
                            "BackendNotFound"
                        } else {
                            "UnsupportedValue"
                        };
                        (false, false, reason, error.to_string())
                    }
                };
                let conditions = vec![
                    condition(
                        "Accepted",
                        accepted,
                        reason,
                        &message,
                        &route["metadata"]["generation"],
                    ),
                    condition(
                        "ResolvedRefs",
                        resolved,
                        if resolved { "ResolvedRefs" } else { reason },
                        &message,
                        &route["metadata"]["generation"],
                    ),
                ];
                parents.push(
                    json!({"parentRef":parent,"controllerName":CONTROLLER,"conditions":conditions}),
                );
            }
            if !parents.is_empty() {
                route_states.push((name.to_owned(), parents, route["status"]["parents"].clone()));
            }
        }
        Active::compile(converted.clone())?;
        for (name, mut parents, existing) in route_states {
            parents.extend(
                existing
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|parent| parent["controllerName"] != CONTROLLER)
                    .cloned(),
            );
            write_status(
                &client,
                &token,
                &self.api,
                &format!("{path}/httproutes/{name}/status"),
                json!({"parents":parents}),
            )
            .await;
        }
        write_status(&client,&token,&self.api,&format!("{API}/gatewayclasses/{class}/status"),
            json!({"conditions":[condition("Accepted",true,"Accepted","Easegress GatewayClass recognized",&gateway_class["metadata"]["generation"])]})).await;
        write_status(&client,&token,&self.api,&format!("{path}/gateways/{}/status",self.name),
            json!({"conditions":[condition("Accepted",true,"Accepted","Easegress Gateway recognized",&gateway["metadata"]["generation"])]})).await;
        Ok(converted)
    }
}

fn condition(kind: &str, active: bool, reason: &str, message: &str, generation: &Value) -> Value {
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    json!({"type":kind,"status":if active{"True"}else{"False"},"reason":reason,"message":message,
        "observedGeneration":generation.as_i64().unwrap_or(1),"lastTransitionTime":timestamp})
}

async fn write_status(
    client: &reqwest::Client,
    token: &str,
    base: &str,
    path: &str,
    status: Value,
) {
    let url = format!("{base}{path}");
    let Ok(response) = client.get(&url).bearer_auth(token).send().await else {
        return;
    };
    let Ok(previous) = response.json::<Value>().await else {
        return;
    };
    if previous["metadata"]["resourceVersion"].is_null() {
        return;
    }
    if stripped_times(previous["status"].clone()) == stripped_times(status.clone()) {
        return;
    }
    let body = json!({"metadata":{"resourceVersion":previous["metadata"]["resourceVersion"]},"status":status});
    if let Ok(response) = client
        .patch(url)
        .bearer_auth(token)
        .header("content-type", "application/merge-patch+json")
        .json(&body)
        .send()
        .await
        && !response.status().is_success()
    {
        tracing::warn!(status=?response.status(), "Gateway API status update rejected");
    }
}

fn stripped_times(mut value: Value) -> Value {
    fn prune(value: &mut Value) {
        if let Some(object) = value.as_object_mut() {
            object.remove("lastTransitionTime");
            object.values_mut().for_each(prune);
        }
        if let Some(array) = value.as_array_mut() {
            array.iter_mut().for_each(prune);
        }
    }
    prune(&mut value);
    value
}

fn is_parent(parent: &Value, namespace: &str, gateway: &str) -> bool {
    parent["group"].as_str().unwrap_or(GROUP) == GROUP
        && parent["kind"].as_str().unwrap_or("Gateway") == "Gateway"
        && parent["namespace"].as_str().unwrap_or(namespace) == namespace
        && parent["name"] == gateway
}

fn compile_parent(
    namespace: &str,
    name: &str,
    route: &Value,
    parent: &Value,
    listeners: &[Value],
    services: &BTreeMap<&str, &Vec<Value>>,
) -> Result<Snapshot> {
    let eligible: Vec<_> = listeners
        .iter()
        .filter(|listener| {
            listener["protocol"] == "HTTP"
                && matches!(
                    listener["allowedRoutes"]["namespaces"]["from"]
                        .as_str()
                        .unwrap_or("Same"),
                    "Same" | "All"
                )
                && parent["sectionName"]
                    .as_str()
                    .is_none_or(|section| listener["name"] == section)
                && parent["port"]
                    .as_u64()
                    .is_none_or(|port| listener["port"] == port)
        })
        .collect();
    ensure!(!eligible.is_empty(), "no matching HTTP listener");
    let route_hosts: Vec<_> = route["spec"]["hostnames"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut hostnames = std::collections::BTreeSet::new();
    let mut unrestricted = false;
    for listener in &eligible {
        let host = listener["hostname"].as_str();
        match (host, route_hosts.as_slice()) {
            (None, []) => unrestricted = true,
            (Some(host), []) => {
                hostnames.insert(host.to_owned());
            }
            (None, hosts) => hostnames.extend(hosts.iter().map(|value| (*value).to_owned())),
            (Some(host), hosts) => {
                for route_host in hosts {
                    if within(host, route_host) {
                        hostnames.insert((*route_host).to_owned());
                    } else if within(route_host, host) {
                        hostnames.insert(host.to_owned());
                    }
                }
            }
        }
    }
    ensure!(
        unrestricted || !hostnames.is_empty(),
        "route and listener hostnames do not intersect"
    );
    let hosts: Vec<String> = if unrestricted {
        vec![]
    } else {
        hostnames.into_iter().collect()
    };
    let rules = route["spec"]["rules"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("HTTPRoute rules are absent"))?;
    let mut result = Snapshot::empty();
    let binding = parent["sectionName"].as_str().unwrap_or("all");
    let port_binding = parent["port"].as_u64().unwrap_or(0);
    for (index, rule) in rules.iter().enumerate() {
        ensure!(
            rule["filters"]
                .as_array()
                .is_none_or(|items| items.is_empty()),
            "HTTPRoute filters are unsupported"
        );
        ensure!(
            rule["timeouts"].is_null()
                && rule["retry"].is_null()
                && rule["sessionPersistence"].is_null(),
            "HTTPRoute extended traffic settings are unsupported"
        );
        let backends = rule["backendRefs"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("HTTPRoute backend missing"))?;
        ensure!(backends.len() == 1, "HTTPRoute requires one backend");
        let backend = &backends[0];
        ensure!(
            backend["namespace"].as_str().unwrap_or(namespace) == namespace
                && backend["kind"].as_str().unwrap_or("Service") == "Service"
                && backend["group"].as_str().unwrap_or("").is_empty()
                && backend["weight"].as_u64().unwrap_or(1) > 0
                && backend["filters"].is_null(),
            "unsupported backend reference"
        );
        let backend_name = backend["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("backend name missing"))?;
        let port = backend["port"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("backend port missing"))?;
        ensure!(
            services
                .get(backend_name)
                .is_some_and(|ports| ports.iter().any(|entry| entry["port"] == port
                    && entry["protocol"].as_str().unwrap_or("TCP") == "TCP")),
            "backend Service or port is absent"
        );
        let target = format!("k8s-{name}-{binding}-{port_binding}-{index}");
        result.targets.insert(target.clone(),serde_json::from_value(json!({"kind":"service","url":format!("http://{backend_name}.{namespace}.svc.cluster.local:{port}")}))?);
        let defaults = vec![json!({"path":{"type":"PathPrefix","value":"/"}})];
        for (match_index, filter) in rule["matches"]
            .as_array()
            .unwrap_or(&defaults)
            .iter()
            .enumerate()
        {
            ensure!(
                filter["headers"]
                    .as_array()
                    .is_none_or(|items| items.is_empty())
                    && filter["queryParams"]
                        .as_array()
                        .is_none_or(|items| items.is_empty()),
                "HTTPRoute header and query matches are unsupported"
            );
            let path_type = match filter["path"]["type"].as_str().unwrap_or("PathPrefix") {
                "PathPrefix" => "segment_prefix",
                "Exact" => "exact",
                _ => anyhow::bail!("HTTPRoute path type unsupported"),
            };
            result.routes.push(serde_json::from_value(
                json!({"name":format!("{target}-{match_index}"),
                "prefix":filter["path"]["value"].as_str().unwrap_or("/"),"path_match":path_type,
                "hostnames":hosts,"methods":[filter["method"].as_str().unwrap_or("*")],
                "target":target,"require_token":false}),
            )?);
        }
    }
    Ok(result)
}

fn within(scope: &str, host: &str) -> bool {
    scope == host
        || scope
            .strip_prefix('*')
            .is_some_and(|suffix| host.ends_with(suffix) && host.len() > suffix.len())
}
