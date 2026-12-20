// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::gateway_managed::{Inventory, Reader, condition, semantically_same};
use crate::*;
use eg_core::{GatewayCertificate, UpstreamSan, UpstreamTls};
use std::net::SocketAddr;

const API: &str = "/apis/gateway.networking.k8s.io/v1";

#[derive(Clone, Default)]
pub(crate) struct Policies(Vec<Policy>);

#[derive(Clone)]
struct Policy {
    resource: Value,
    validation: std::result::Result<Validation, &'static str>,
}

#[derive(Clone)]
struct Validation {
    hostname: String,
    ca_pem: Vec<String>,
    system_roots: bool,
    sans: Vec<UpstreamSan>,
}

async fn validate(
    reader: &Reader<'_>,
    namespace: &str,
    value: &Value,
) -> std::result::Result<Validation, &'static str> {
    let hostname = value["hostname"].as_str().ok_or("Invalid")?.to_owned();
    if !matches!(
        rustls::pki_types::ServerName::try_from(hostname.as_str()),
        Ok(rustls::pki_types::ServerName::DnsName(_))
    ) {
        return Err("Invalid");
    }
    let ca_pem = trust_bundle(reader, namespace, &value["caCertificateRefs"]).await?;
    let system_roots = value["wellKnownCACertificates"] == "System";
    crate::gateway_tls::ca_store(&ca_pem, system_roots).map_err(|_| "InvalidCACertificateRef")?;
    let mut sans = Vec::new();
    for name in value["subjectAltNames"].as_array().into_iter().flatten() {
        sans.push(match name["type"].as_str() {
            Some("Hostname") => {
                UpstreamSan::Hostname(name["hostname"].as_str().ok_or("Invalid")?.into())
            }
            Some("URI") => UpstreamSan::Uri(name["uri"].as_str().ok_or("Invalid")?.into()),
            _ => return Err("Invalid"),
        });
    }
    Ok(Validation {
        hostname,
        ca_pem,
        system_roots,
        sans,
    })
}

pub(crate) async fn trust_bundle(
    reader: &Reader<'_>,
    namespace: &str,
    refs: &Value,
) -> std::result::Result<Vec<String>, &'static str> {
    let mut certificates = Vec::new();
    for reference in refs.as_array().into_iter().flatten() {
        let name = reference["name"]
            .as_str()
            .ok_or("InvalidCACertificateRef")?;
        let group = reference["group"].as_str().unwrap_or("");
        let object = match (group, reference["kind"].as_str()) {
            ("", Some("ConfigMap")) => {
                let path = format!("/api/v1/namespaces/{namespace}/configmaps/{name}");
                reader
                    .get(&path)
                    .await
                    .map(|resource| resource["data"]["ca.crt"].clone())
            }
            ("certificates.k8s.io", Some("ClusterTrustBundle")) => {
                let path = format!("/apis/certificates.k8s.io/v1/clustertrustbundles/{name}");
                reader
                    .get(&path)
                    .await
                    .map(|resource| resource["spec"]["trustBundle"].clone())
            }
            _ => return Err("InvalidKind"),
        }
        .map_err(|_| "InvalidCACertificateRef")?;
        let pem = object.as_str().ok_or("InvalidCACertificateRef")?.to_owned();
        crate::gateway_tls::ca_store(std::slice::from_ref(&pem), false)
            .map_err(|_| "InvalidCACertificateRef")?;
        certificates.push(pem);
    }
    Ok(certificates)
}

impl Policies {
    pub(crate) async fn read(reader: &Reader<'_>) -> Result<Self> {
        let path = format!("{API}/backendtlspolicies");
        let list = reader.get_optional(&path).await?;
        let mut policies =
            futures_util::future::join_all(list["items"].as_array().into_iter().flatten().map(
                |resource| async {
                    let namespace = resource["metadata"]["namespace"]
                        .as_str()
                        .unwrap_or_default();
                    Policy {
                        validation: validate(reader, namespace, &resource["spec"]["validation"])
                            .await,
                        resource: resource.clone(),
                    }
                },
            ))
            .await;
        policies.sort_by_cached_key(|policy| {
            (
                policy.resource["metadata"]["creationTimestamp"].to_string(),
                policy.resource["metadata"]["namespace"].to_string(),
                policy.resource["metadata"]["name"].to_string(),
            )
        });
        Ok(Self(policies))
    }

    pub(crate) fn config(
        &self,
        service: &Value,
        port: &Value,
        address: Option<SocketAddr>,
        identity: Option<&GatewayCertificate>,
    ) -> std::result::Result<Option<UpstreamTls>, &'static str> {
        let Some(policy) = self
            .0
            .iter()
            .filter_map(|policy| {
                policy
                    .section_match(service, port)
                    .map(|specific| (policy, specific))
            })
            .fold(None, |current, candidate| match current {
                Some((_, true)) => current,
                None => Some(candidate),
                Some(_) if candidate.1 => Some(candidate),
                _ => current,
            })
            .map(|(policy, _)| policy)
        else {
            return Ok(None);
        };
        let config = policy.validation.as_ref().map_err(|reason| *reason)?;
        Ok(Some(UpstreamTls {
            hostname: config.hostname.clone(),
            address: address.ok_or("BackendNotFound")?,
            ca_pem: config.ca_pem.clone(),
            system_roots: config.system_roots,
            sans: config.sans.clone(),
            identity: identity.cloned(),
        }))
    }

    pub(crate) async fn status(
        &self,
        reader: &Reader<'_>,
        gateway: &Value,
        controller: &str,
        attached: &[(&Value, &Value)],
    ) -> Result<()> {
        let ancestor = json!({"group":"gateway.networking.k8s.io","kind":"Gateway",
            "name":gateway["metadata"]["name"],"namespace":gateway["metadata"]["namespace"]});
        for (order, policy) in self.0.iter().enumerate() {
            let resource = &policy.resource;
            let mut statuses = resource["status"]["ancestors"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let previous = statuses.iter().position(|status| {
                status["controllerName"] == controller
                    && status["ancestorRef"]["name"] == ancestor["name"]
                    && status["ancestorRef"]["namespace"] == ancestor["namespace"]
                    && status["ancestorRef"]["kind"] == "Gateway"
                    && status["ancestorRef"]["group"] == "gateway.networking.k8s.io"
            });
            let applies = attached
                .iter()
                .any(|(service, port)| policy.section_match(service, port).is_some());
            if applies {
                let conflicts = self.0[..order].iter().any(|older| {
                    attached.iter().any(|(service, port)| {
                        match (
                            policy.section_match(service, port),
                            older.section_match(service, port),
                        ) {
                            (Some(a), Some(b)) => a == b,
                            _ => false,
                        }
                    })
                });
                let validation = policy.validation.as_ref().err().copied();
                let accepted = if conflicts {
                    "Conflicted"
                } else if validation.is_some() {
                    "NoValidCACertificate"
                } else {
                    "Accepted"
                };
                let generation = &resource["metadata"]["generation"];
                let status = json!({"ancestorRef":ancestor,"controllerName":controller,"conditions":[
                    condition("Accepted",accepted=="Accepted",accepted,generation),
                    condition("ResolvedRefs",validation.is_none(),validation.unwrap_or("ResolvedRefs"),generation)
                ]});
                if let Some(position) = previous {
                    statuses[position] = status;
                } else {
                    statuses.push(status);
                }
            } else if let Some(position) = previous {
                statuses.remove(position);
            } else {
                continue;
            }
            if !semantically_same(&resource["status"]["ancestors"], &json!(statuses)) {
                let ns = resource["metadata"]["namespace"]
                    .as_str()
                    .unwrap_or_default();
                let name = resource["metadata"]["name"].as_str().unwrap_or_default();
                reader
                    .patch_status(
                        &format!("{API}/namespaces/{ns}/backendtlspolicies/{name}"),
                        resource,
                        json!({"ancestors":statuses}),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

impl Policy {
    fn section_match(&self, service: &Value, port: &Value) -> Option<bool> {
        if self.resource["metadata"]["namespace"] != service["metadata"]["namespace"] {
            return None;
        }
        self.resource["spec"]["targetRefs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|target| {
                target["group"] == ""
                    && target["kind"] == "Service"
                    && target["name"] == service["metadata"]["name"]
            })
            .filter_map(|target| match target["sectionName"].as_str() {
                Some(name) if port["name"] == name => Some(true),
                None => Some(false),
                _ => None,
            })
            .max()
    }
}

pub(crate) fn attached_services<'a>(
    inventory: Inventory<'a>,
    routes: &[&Value],
) -> Vec<(&'a Value, &'a Value)> {
    let mut services = Vec::new();
    for route in routes {
        let ns = route["metadata"]["namespace"].as_str().unwrap_or_default();
        let kind = route["kind"].as_str().unwrap_or_default();
        for rule in route["spec"]["rules"].as_array().into_iter().flatten() {
            let primary = rule["backendRefs"].as_array().into_iter().flatten();
            let mirrors = rule["filters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|filter| filter["type"] == "RequestMirror")
                .map(|filter| &filter["requestMirror"]["backendRef"]);
            for backend in primary.chain(mirrors) {
                let target_ns = backend["namespace"].as_str().unwrap_or(ns);
                let Some(name) = backend["name"].as_str() else {
                    continue;
                };
                if !crate::gateway_managed::grant_allows(
                    inventory.grants,
                    ns,
                    kind,
                    target_ns,
                    "",
                    "Service",
                    name,
                ) {
                    continue;
                }
                if let Some(service) = inventory.services["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|service| {
                        service["metadata"]["namespace"] == target_ns
                            && service["metadata"]["name"] == name
                    })
                    && let Some(port) = service["spec"]["ports"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|port| port["port"] == backend["port"])
                {
                    services.push((service, port));
                }
            }
        }
    }
    services
}
