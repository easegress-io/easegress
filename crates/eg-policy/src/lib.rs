use anyhow::{Result, ensure};
use cel_interpreter::{Context, Program, Value as CelValue};
use eg_core::{FlowNode, Snapshot};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;

pub struct Compiled {
    expressions: BTreeMap<String, Program>,
    patterns: BTreeMap<String, Vec<Regex>>,
    reversible: BTreeMap<String, Vec<Regex>>,
    #[cfg(feature = "wasm")]
    plugins: BTreeMap<String, wasm::Plugin>,
}
impl Compiled {
    pub fn new(snapshot: &Snapshot) -> Result<Self> {
        snapshot.validate()?;
        let mut expressions = BTreeMap::new();
        let mut patterns = BTreeMap::new();
        let mut reversible = BTreeMap::new();
        #[cfg(feature = "wasm")]
        let mut plugins = BTreeMap::new();
        for (name, policy) in &snapshot.policies {
            if let Some(budget) = &policy.budget {
                ensure!(
                    budget.limit_microusd < 9_007_199_254_740_992,
                    "budget exceeds the exact distributed integer range"
                );
                ensure!(
                    (1..=100).contains(&budget.soft_limit_percent),
                    "budget soft limit must be between 1 and 100 percent"
                );
                budget.wallet(name, "validation", None)?;
                if let Some(target) = &budget.fallback_target {
                    ensure!(
                        snapshot.targets.contains_key(target),
                        "budget fallback target is missing"
                    );
                }
            }
            if let Some(cache) = &policy.semantic_cache {
                ensure!(
                    snapshot.targets.contains_key(&cache.embedding_target),
                    "cache embedding target is missing"
                );
                ensure!(
                    cache
                        .collection
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                        && !cache.collection.is_empty(),
                    "invalid cache collection"
                );
                ensure!(
                    cache.threshold.is_finite() && (0.0..=1.0).contains(&cache.threshold),
                    "cache threshold must be in [0,1]"
                );
                ensure!(
                    (1..=86400 * 30).contains(&cache.ttl_seconds),
                    "cache TTL must be between 1 second and 30 days"
                );
                ensure!(
                    matches!(url_scheme(&cache.qdrant_url), Some("http" | "https")),
                    "invalid Qdrant URL"
                );
            }
            if let Some(expr) = &policy.allow {
                expressions.insert(
                    expr.clone(),
                    Program::compile(expr).map_err(|error| anyhow::anyhow!(error.to_string()))?,
                );
            }
            patterns.insert(
                name.clone(),
                policy
                    .redact
                    .iter()
                    .map(|p| Regex::new(p))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            reversible.insert(
                name.clone(),
                policy
                    .mask_and_restore
                    .iter()
                    .map(|pattern| Regex::new(pattern))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            if let Some(path) = &policy.plugin {
                use sha2::Digest;
                let digest = hex::encode(sha2::Sha256::digest(std::fs::read(path)?));
                ensure!(
                    policy.plugin_sha256.as_deref() == Some(digest.as_str()),
                    "plugin {path} requires a matching plugin_sha256"
                );
                #[cfg(feature = "wasm")]
                plugins.insert(
                    name.clone(),
                    wasm::Plugin::new(path, policy.plugin_memory_bytes, policy.plugin_fuel)?,
                );
                #[cfg(not(feature = "wasm"))]
                anyhow::bail!("plugin {path} requires building eg with --features wasm");
            }
        }
        for flow in snapshot.flows.values() {
            for node in flow.nodes.values() {
                if let FlowNode::Branch { expression, .. } = node {
                    expressions.insert(
                        expression.clone(),
                        Program::compile(expression)
                            .map_err(|error| anyhow::anyhow!(error.to_string()))?,
                    );
                }
            }
        }
        Ok(Self {
            expressions,
            patterns,
            reversible,
            #[cfg(feature = "wasm")]
            plugins,
        })
    }
    pub fn evaluate(&self, expression: &str, request: &Value) -> Result<bool> {
        let program = self
            .expressions
            .get(expression)
            .ok_or_else(|| anyhow::anyhow!("expression was not compiled"))?;
        let mut context = Context::default();
        context.add_variable("request", request)?;
        match program.execute(&context)? {
            CelValue::Bool(value) => Ok(value),
            _ => anyhow::bail!("policy expression must return a boolean"),
        }
    }
    pub fn redact(&self, policies: &[String], text: &str) -> String {
        policies
            .iter()
            .filter_map(|name| self.patterns.get(name))
            .flatten()
            .fold(text.to_string(), |output, regex| {
                regex.replace_all(&output, "[REDACTED]").into_owned()
            })
    }
    pub fn transform(&self, policies: &[String], mut body: Value) -> Result<Value> {
        for name in policies {
            #[cfg(feature = "wasm")]
            if let Some(plugin) = self.plugins.get(name) {
                body = plugin.run(&body)?;
            }
            let text = serde_json::to_string(&body)?;
            let redacted = self.redact(std::slice::from_ref(name), &text);
            body = serde_json::from_str(&redacted)?;
        }
        Ok(body)
    }
    pub fn mask(&self, policies: &[String], body: &mut Value, nonce: &str) -> Result<PrivacyMap> {
        let mut masks = PrivacyMap::default();
        for regex in policies
            .iter()
            .filter_map(|name| self.reversible.get(name))
            .flatten()
        {
            map_strings(body, &mut |text| {
                regex
                    .replace_all(text, |matches: &regex::Captures<'_>| {
                        let original = &matches[0];
                        if original.is_empty() {
                            return String::new();
                        }
                        let marker = format!("__EG_{}_{}__", nonce, masks.values.len());
                        masks.values.push((marker.clone(), original.to_owned()));
                        marker
                    })
                    .into_owned()
            });
            ensure!(
                masks.values.len() <= 4096,
                "request contains too many privacy matches"
            );
        }
        Ok(masks)
    }
    pub fn permits(
        &self,
        snapshot: &Snapshot,
        policies: &[String],
        request: &Value,
        host: &str,
        tool: Option<&str>,
        bytes: usize,
    ) -> Result<bool> {
        let mut approval = false;
        for name in policies {
            let policy = &snapshot.policies[name];
            if let Some(expr) = &policy.allow {
                ensure!(
                    self.evaluate(expr, request)?,
                    "policy {name} rejected request"
                );
            }
            ensure!(
                policy.allowed_hosts.is_empty() || policy.allowed_hosts.contains(host),
                "policy {name} rejected destination"
            );
            ensure!(
                policy.max_input_bytes.is_none_or(|limit| bytes <= limit),
                "policy {name} rejected input size"
            );
            if let Some(tool) = tool {
                ensure!(
                    !policy.denied_tools.contains(tool),
                    "policy {name} denied tool {tool}"
                );
                approval |= policy.approval_tools.contains(tool);
            }
        }
        Ok(approval)
    }
}

#[derive(Default)]
pub struct PrivacyMap {
    values: Vec<(String, String)>,
}
impl PrivacyMap {
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
    pub fn restore(&self, mut text: String) -> Result<String> {
        for (marker, original) in &self.values {
            if text.contains(marker) {
                let escaped = serde_json::to_string(original)?;
                text = text.replace(marker, &escaped[1..escaped.len() - 1]);
            }
        }
        Ok(text)
    }
}
fn map_strings(value: &mut Value, transform: &mut impl FnMut(&str) -> String) {
    match value {
        Value::String(text) => *text = transform(text),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| map_strings(value, transform)),
        Value::Object(values) => values
            .values_mut()
            .for_each(|value| map_strings(value, transform)),
        _ => {}
    }
}

fn url_scheme(url: &str) -> Option<&str> {
    url.split_once("://").map(|pair| pair.0)
}

#[cfg(feature = "wasm")]
mod wasm {
    use anyhow::Result;
    use serde_json::Value;
    use wasmtime::{
        Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
        component::{Component, Linker},
    };

    pub struct Plugin {
        engine: Engine,
        component: Component,
        memory: usize,
        fuel: u64,
    }
    impl Plugin {
        pub fn new(path: &str, memory: usize, fuel: u64) -> Result<Self> {
            let mut config = Config::new();
            config.consume_fuel(true);
            config.wasm_component_model(true);
            let engine = Engine::new(&config)?;
            let component = Component::from_file(&engine, path)?;
            let plugin = Self {
                engine,
                component,
                memory,
                fuel,
            };
            let mut store = Store::new(
                &plugin.engine,
                StoreLimitsBuilder::new().memory_size(memory).build(),
            );
            store.limiter(|limits| limits);
            store.set_fuel(fuel)?;
            let instance =
                Linker::new(&plugin.engine).instantiate(&mut store, &plugin.component)?;
            instance.get_typed_func::<(String,), (String,)>(&mut store, "transform")?;
            Ok(plugin)
        }
        pub fn run(&self, input: &Value) -> Result<Value> {
            let limits = StoreLimitsBuilder::new()
                .memory_size(self.memory)
                .instances(4)
                .memories(4)
                .tables(4)
                .build();
            let mut store: Store<StoreLimits> = Store::new(&self.engine, limits);
            store.limiter(|limits| limits);
            store.set_fuel(self.fuel)?;
            let linker = Linker::new(&self.engine);
            let instance = linker.instantiate(&mut store, &self.component)?;
            let transform =
                instance.get_typed_func::<(String,), (String,)>(&mut store, "transform")?;
            let (output,) = transform.call(&mut store, (serde_json::to_string(input)?,))?;
            Ok(serde_json::from_str(&output)?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evaluates_and_redacts_without_accepting_invalid_programs() {
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({"policies":{"guard":{"allow":"request.identity == 'alice'", "redact":["sk-[a-z]+"]}}})).unwrap();
        let compiled = Compiled::new(&snapshot).unwrap();
        assert!(
            compiled
                .evaluate(
                    "request.identity == 'alice'",
                    &serde_json::json!({"identity":"alice"})
                )
                .unwrap()
        );
        assert!(
            !compiled
                .evaluate(
                    "request.identity == 'alice'",
                    &serde_json::json!({"identity":"bob"})
                )
                .unwrap()
        );
        assert_eq!(
            compiled.redact(&["guard".into()], "key=sk-secret"),
            "key=[REDACTED]"
        );
    }

    #[test]
    #[cfg(feature = "wasm")]
    fn component_contract_and_resource_limits_are_enforced() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/identity.component.wat");
        let plugin = wasm::Plugin::new(path.to_str().unwrap(), 65536, 10000).unwrap();
        let input = serde_json::json!({"message":"hello","tool":{"name":"read"}});
        assert_eq!(plugin.run(&input).unwrap(), input);
        assert!(wasm::Plugin::new(path.to_str().unwrap(), 1, 10000).is_err());
        let looping = r#"(component
            (core module $m
                (memory (export "memory") 1)
                (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
                (func (export "transform") (param i32 i32) (result i32) (loop $forever br $forever) i32.const 0))
            (core instance $i (instantiate $m))
            (alias core export $i "memory" (core memory $memory))
            (alias core export $i "realloc" (core func $realloc))
            (alias core export $i "transform" (core func $transform))
            (func (export "transform") (param "input" string) (result string)
                (canon lift (core func $transform) (memory $memory) (realloc $realloc))))"#;
        let temporary =
            std::env::temp_dir().join(format!("eg-component-fuel-{}.wat", std::process::id()));
        std::fs::write(&temporary, looping).unwrap();
        let plugin = wasm::Plugin::new(temporary.to_str().unwrap(), 65536, 100).unwrap();
        assert!(plugin.run(&input).is_err());
        std::fs::remove_file(temporary).unwrap();
    }
}
