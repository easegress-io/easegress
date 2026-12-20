// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::gateway_managed::{self, Reader};
use crate::*;
use sha2::{Digest, Sha256};

pub(crate) const LIST: &str = "/apis/gateway.networking.k8s.io/v1/listenersets";

pub(crate) struct Layout<'a> {
    pub gateway: Value,
    sets: Vec<Set<'a>>,
}

struct Set<'a> {
    resource: &'a Value,
    allowed: bool,
    entries: Vec<Entry>,
}

struct Entry {
    name: String,
    effective_name: String,
    conflict: Option<&'static str>,
}

impl<'a> Layout<'a> {
    pub(crate) fn resolve(gateway: &Value, set_list: &'a Value, namespaces: &Value) -> Self {
        let namespace = gateway["metadata"]["namespace"]
            .as_str()
            .unwrap_or_default();
        let name = gateway["metadata"]["name"].as_str().unwrap_or_default();
        let mut effective = gateway.clone();
        let mut listeners = effective["spec"]["listeners"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut sets = Vec::new();
        let mut resources = set_list["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|set| {
                gateway_managed::matches_parent(
                    &set["spec"]["parentRef"],
                    set["metadata"]["namespace"].as_str().unwrap_or_default(),
                    namespace,
                    name,
                )
            })
            .collect::<Vec<_>>();
        resources.sort_by_key(|set| {
            (
                set["metadata"]["creationTimestamp"].as_str(),
                set["metadata"]["namespace"].as_str(),
                set["metadata"]["name"].as_str(),
            )
        });
        for resource in resources {
            let set_ns = resource["metadata"]["namespace"]
                .as_str()
                .unwrap_or_default();
            let set_name = resource["metadata"]["name"].as_str().unwrap_or_default();
            let scope = &gateway["spec"]["allowedListeners"]["namespaces"];
            let allowed = match scope["from"].as_str().unwrap_or("None") {
                "All" => true,
                "Same" => set_ns == namespace,
                "Selector" => namespaces["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|ns| ns["metadata"]["name"] == set_ns)
                    .is_some_and(|ns| {
                        gateway_managed::selector_matches(
                            &scope["selector"],
                            &ns["metadata"]["labels"],
                        )
                    }),
                _ => false,
            };
            let mut set = Set {
                resource,
                allowed,
                entries: Vec::new(),
            };
            let hash = hex::encode(Sha256::digest(format!("{set_ns}/{set_name}")));
            for listener in resource["spec"]["listeners"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let original = listener["name"].as_str().unwrap_or_default();
                let effective_name = format!("ls-{}-{original}", &hash[..12]);
                let conflict = listeners
                    .iter()
                    .filter(|other| {
                        other["port"] == listener["port"]
                            && (other["protocol"] == "UDP") == (listener["protocol"] == "UDP")
                    })
                    .find_map(|other| {
                        if other["protocol"] != listener["protocol"] {
                            Some("ProtocolConflict")
                        } else if other["hostname"].as_str() == listener["hostname"].as_str() {
                            Some("HostnameConflict")
                        } else {
                            None
                        }
                    });
                if allowed && conflict.is_none() {
                    let mut merged = listener.clone();
                    merged["name"] = json!(effective_name);
                    merged["_listenerSet"] =
                        json!({"name":set_name,"namespace":set_ns,"section":original});
                    listeners.push(merged);
                }
                set.entries.push(Entry {
                    name: original.into(),
                    effective_name,
                    conflict,
                });
            }
            sets.push(set);
        }
        effective["spec"]["listeners"] = json!(listeners);
        effective["_listenerSets"]=json!(sets.iter().map(|set| json!({
            "name":set.resource["metadata"]["name"],"namespace":set.resource["metadata"]["namespace"]
        })).collect::<Vec<_>>());
        Self {
            gateway: effective,
            sets,
        }
    }

    pub(crate) async fn status(
        &self,
        reader: &Reader<'_>,
        listeners: &mut Vec<Value>,
        programmed: bool,
    ) -> Result<usize> {
        let mut attached = 0;
        for set in &self.sets {
            let mut entries = Vec::new();
            if set.allowed {
                for entry in &set.entries {
                    let mut status = if let Some(reason) = entry.conflict {
                        let generation = &set.resource["metadata"]["generation"];
                        json!({"attachedRoutes":0,"supportedKinds":[],"conditions":[
                            gateway_managed::condition("Accepted",false,reason,generation),
                            gateway_managed::condition("Programmed",false,reason,generation),
                            gateway_managed::condition("Conflicted",true,reason,generation)
                        ]})
                    } else if let Some(position) = listeners
                        .iter()
                        .position(|status| status["name"] == entry.effective_name)
                    {
                        listeners.remove(position)
                    } else {
                        continue;
                    };
                    status["name"] = json!(entry.name);
                    for condition in status["conditions"].as_array_mut().unwrap() {
                        condition["observedGeneration"] =
                            set.resource["metadata"]["generation"].clone();
                    }
                    entries.push(status);
                }
            }
            let accepted = entries.iter().any(|entry| {
                entry["conditions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|condition| {
                        condition["type"] == "Accepted" && condition["status"] == "True"
                    })
            });
            attached += usize::from(accepted);
            let ready = accepted && programmed;
            let reason = if set.allowed {
                "ListenersNotValid"
            } else {
                "NotAllowed"
            };
            let generation = &set.resource["metadata"]["generation"];
            let status = json!({"conditions":[
                gateway_managed::condition("Accepted",accepted,if accepted {"Accepted"} else {reason},generation),
                gateway_managed::condition("Programmed",ready,if ready {"Programmed"} else if accepted {"Pending"} else {reason},generation)
            ],"listeners":entries});
            if !gateway_managed::semantically_same(&set.resource["status"], &status) {
                let namespace = set.resource["metadata"]["namespace"]
                    .as_str()
                    .unwrap_or_default();
                let name = set.resource["metadata"]["name"]
                    .as_str()
                    .unwrap_or_default();
                reader.patch_status(&format!("/apis/gateway.networking.k8s.io/v1/namespaces/{namespace}/listenersets/{name}"),
                    set.resource,status).await?;
            }
        }
        Ok(attached)
    }
}

pub(crate) fn owns_parent(gateway: &Value, parent: &Value, route_ns: &str) -> bool {
    let ns = gateway["metadata"]["namespace"]
        .as_str()
        .unwrap_or_default();
    let name = gateway["metadata"]["name"].as_str().unwrap_or_default();
    gateway_managed::matches_parent(parent, route_ns, ns, name)
        || gateway["_listenerSets"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|set| set_parent(parent, route_ns, set))
}

pub(crate) fn matching_parent(
    parent: &Value,
    route_ns: &str,
    gateway_ns: &str,
    gateway_name: &str,
    listener: &Value,
) -> bool {
    if listener["_listenerSet"].is_null() {
        gateway_managed::matches_parent(parent, route_ns, gateway_ns, gateway_name)
    } else {
        set_parent(parent, route_ns, &listener["_listenerSet"])
    }
}

fn set_parent(parent: &Value, route_ns: &str, set: &Value) -> bool {
    parent["kind"] == "ListenerSet"
        && parent["group"]
            .as_str()
            .unwrap_or("gateway.networking.k8s.io")
            == "gateway.networking.k8s.io"
        && parent["name"] == set["name"]
        && parent["namespace"].as_str().unwrap_or(route_ns) == set["namespace"]
}
