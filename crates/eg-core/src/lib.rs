use anyhow::{Result, bail, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    #[serde(default = "schema_version")]
    pub schema: u32,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub listeners: Vec<Listener>,
    #[serde(default)]
    pub targets: BTreeMap<String, Target>,
    #[serde(default)]
    pub policies: BTreeMap<String, Policy>,
    #[serde(default)]
    pub flows: BTreeMap<String, Flow>,
    #[serde(default)]
    pub routes: Vec<Route>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gateway_listeners: Vec<GatewayListener>,
    #[serde(default)]
    pub mcp_policies: Vec<String>,
    /// Operator-approved, read-only MCP calls eligible for Save as Tool.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub recipe_sources: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_recipes: BTreeMap<String, ToolRecipe>,
}
fn schema_version() -> u32 {
    1
}
fn yes() -> bool {
    true
}
fn default_methods() -> Vec<String> {
    vec!["GET".into(), "POST".into()]
}
fn default_timeout() -> u64 {
    60_000
}
fn default_memory() -> usize {
    16 * 1024 * 1024
}
fn default_fuel() -> u64 {
    1_000_000
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    pub name: String,
    pub bind: String,
    #[serde(default)]
    pub protocol: ListenerProtocol,
    pub target: Option<String>,
    pub certificate: Option<String>,
    pub private_key: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListenerProtocol {
    #[default]
    Http,
    Https,
    Http3,
    Tcp,
    GatewayTcp,
    GatewayUdp,
    GatewayTls,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub kind: TargetKind,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub http2_prior_knowledge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_tls: Option<UpstreamTls>,
    pub credential: Option<String>,
    #[serde(default)]
    pub protocol: ModelProtocol,
    pub model: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub input_microusd_per_token: u64,
    #[serde(default)]
    pub output_microusd_per_token: u64,
    #[serde(default)]
    pub input_nanousd_per_token: u64,
    #[serde(default)]
    pub output_nanousd_per_token: u64,
    #[serde(default)]
    pub request_cost_microusd: u64,
    #[serde(default)]
    pub policies: Vec<String>,
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}
impl Target {
    pub fn cost(&self, input: u64, output: u64) -> u64 {
        let input_rate = u128::from(self.input_microusd_per_token) * 1000
            + u128::from(self.input_nanousd_per_token);
        let output_rate = u128::from(self.output_microusd_per_token) * 1000
            + u128::from(self.output_nanousd_per_token);
        let nanos = u128::from(input)
            .saturating_mul(input_rate)
            .saturating_add(u128::from(output).saturating_mul(output_rate));
        u64::try_from(nanos.saturating_add(999) / 1000)
            .unwrap_or(u64::MAX)
            .saturating_add(self.request_cost_microusd)
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Service,
    Model,
    Tool,
    Egress,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelProtocol {
    #[default]
    Openai,
    Anthropic,
    Ollama,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecipeVersion {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    String,
    Integer,
    Number,
    Boolean,
    Array,
    Object,
}

impl FieldType {
    pub fn of(value: &Value) -> Option<Self> {
        Some(match value {
            Value::String(_) => Self::String,
            Value::Number(number) if number.is_i64() || number.is_u64() => Self::Integer,
            Value::Number(_) => Self::Number,
            Value::Bool(_) => Self::Boolean,
            Value::Array(_) => Self::Array,
            Value::Object(_) => Self::Object,
            Value::Null => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum ToolBinding {
    Parameter { input: String },
    Result { step: usize, field: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolStep {
    pub tool: String,
    pub arguments: BTreeMap<String, ToolBinding>,
    pub outputs: BTreeMap<String, FieldType>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolRecipe {
    pub version: String,
    pub description: String,
    pub inputs: BTreeMap<String, FieldType>,
    pub steps: Vec<ToolStep>,
}

pub fn valid_tool_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl ToolRecipe {
    pub fn validate(&self, sources: &BTreeSet<String>) -> Result<()> {
        ensure!(
            (1..=16).contains(&self.steps.len()),
            "a tool needs 1 to 16 steps"
        );
        ensure!(
            !self.description.trim().is_empty() && self.description.len() <= 512,
            "provide a tool description up to 512 bytes"
        );
        ensure!(
            self.inputs.keys().all(|key| valid_tool_key(key)),
            "invalid input name"
        );
        let mut used = BTreeSet::new();
        for (index, step) in self.steps.iter().enumerate() {
            ensure!(
                sources.contains(&step.tool),
                "tool {} is not a read-only recipe source",
                step.tool
            );
            ensure!(
                !step.outputs.is_empty()
                    && step.outputs.len() <= 64
                    && step.arguments.len() <= 64
                    && step
                        .outputs
                        .keys()
                        .chain(step.arguments.keys())
                        .all(|key| valid_tool_key(key)),
                "invalid step fields"
            );
            for source in step.arguments.values() {
                match source {
                    ToolBinding::Parameter { input } => {
                        ensure!(self.inputs.contains_key(input), "unknown input {input}");
                        used.insert(input);
                    }
                    ToolBinding::Result { step, field } => {
                        ensure!(
                            *step < index && self.steps[*step].outputs.contains_key(field),
                            "invalid dependency in step {index}"
                        );
                    }
                }
            }
        }
        ensure!(used.len() == self.inputs.len(), "unused tool input");
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub recipe: Option<RecipeVersion>,
    pub allow: Option<String>,
    #[serde(default)]
    pub denied_tools: BTreeSet<String>,
    #[serde(default)]
    pub approval_tools: BTreeSet<String>,
    #[serde(default)]
    pub allowed_hosts: BTreeSet<String>,
    #[serde(default)]
    pub redact: Vec<String>,
    #[serde(default)]
    pub mask_and_restore: Vec<String>,
    pub requests_per_minute: Option<u64>,
    pub max_input_bytes: Option<usize>,
    pub max_output_tokens: Option<u64>,
    pub plugin: Option<String>,
    pub plugin_sha256: Option<String>,
    pub semantic_cache: Option<SemanticCache>,
    pub opa_url: Option<String>,
    pub budget: Option<Budget>,
    #[serde(default = "default_memory")]
    pub plugin_memory_bytes: usize,
    #[serde(default = "default_fuel")]
    pub plugin_fuel: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub limit_microusd: u64,
    #[serde(default)]
    pub period: BudgetPeriod,
    #[serde(default)]
    pub scope: BudgetScope,
    #[serde(default = "utc_timezone")]
    pub timezone: String,
    pub fallback_target: Option<String>,
    #[serde(default = "default_soft_limit")]
    pub soft_limit_percent: u64,
}
fn utc_timezone() -> String {
    "UTC".into()
}
fn default_soft_limit() -> u64 {
    90
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetPeriod {
    Lifetime,
    #[default]
    Month,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetScope {
    Task,
    #[default]
    Identity,
    Global,
}
impl Budget {
    pub fn wallet(&self, policy: &str, identity: &str, task_id: Option<&str>) -> Result<String> {
        let owner = match self.scope {
            BudgetScope::Task => task_id.unwrap_or(identity),
            BudgetScope::Identity => identity,
            BudgetScope::Global => "workspace",
        };
        let period = match self.period {
            BudgetPeriod::Lifetime => "lifetime".into(),
            BudgetPeriod::Month => {
                let timezone: chrono_tz::Tz = self
                    .timezone
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid budget timezone"))?;
                chrono::Utc::now()
                    .with_timezone(&timezone)
                    .format("%Y-%m")
                    .to_string()
            }
        };
        Ok(serde_json::to_string(&serde_json::json!([
            policy, self.scope, owner, period
        ]))?)
    }
    pub fn allowance(&self) -> u64 {
        if self.fallback_target.is_some() {
            (u128::from(self.limit_microusd) * u128::from(self.soft_limit_percent) / 100) as u64
        } else {
            self.limit_microusd
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SemanticCache {
    pub embedding_target: String,
    pub qdrant_url: String,
    pub credential: Option<String>,
    pub collection: String,
    pub threshold: f32,
    pub ttl_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    pub entry: String,
    pub nodes: BTreeMap<String, FlowNode>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FlowNode {
    Policy {
        policy: String,
        next: String,
    },
    Branch {
        expression: String,
        on_true: String,
        on_false: String,
    },
    Proxy {
        target: String,
        fallback: Option<String>,
    },
    Reject {
        status: u16,
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub name: String,
    pub prefix: String,
    #[serde(default = "default_methods")]
    pub methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hostnames: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_match: Option<PathMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<GatewayRule>,
    pub target: Option<String>,
    pub flow: Option<String>,
    #[serde(default)]
    pub policies: Vec<String>,
    #[serde(default = "yes")]
    pub require_token: bool,
    #[serde(default)]
    pub strip_prefix: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GatewayListener {
    pub name: String,
    pub port: u16,
    pub hostname: Option<String>,
    #[serde(default)]
    pub transport: GatewayTransport,
    pub tls: Option<GatewayCertificate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontend_validation: Option<FrontendValidation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_filters: Vec<ListenerRequestFilter>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListenerRequestFilter {
    HttpAuthorization {
        target: String,
        path_prefix: String,
        allowed_headers: Vec<String>,
        allowed_response_headers: Vec<String>,
        body_limit: usize,
    },
    Invalid,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrontendValidation {
    pub ca_pem: Vec<String>,
    pub allow_insecure_fallback: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GatewayCertificate {
    pub certificate: String,
    pub private_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpstreamTls {
    pub hostname: String,
    pub address: std::net::SocketAddr,
    pub ca_pem: Vec<String>,
    pub system_roots: bool,
    pub sans: Vec<UpstreamSan>,
    pub identity: Option<GatewayCertificate>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum UpstreamSan {
    Hostname(String),
    Uri(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GatewayTransport {
    #[default]
    Http,
    Tcp,
    Udp,
    Tls,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayRule {
    pub listener: Option<String>,
    pub original_hostnames: Option<Vec<String>>,
    pub headers: BTreeMap<String, String>,
    pub query: BTreeMap<String, String>,
    pub grpc: bool,
    pub backends: Vec<GatewayBackend>,
    pub request_headers: HeaderEdits,
    pub response_headers: HeaderEdits,
    pub redirect: Option<GatewayRedirect>,
    pub rewrite: Option<GatewayRewrite>,
    pub timeout_ms: Option<u64>,
    pub retry: Option<GatewayRetry>,
    pub cors: Option<GatewayCors>,
    pub mirrors: Vec<GatewayMirror>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GatewayMirror {
    pub backend: GatewayBackend,
    pub numerator: u64,
    pub denominator: u64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayRetry {
    pub attempts: u16,
    pub codes: Vec<u16>,
    pub backoff_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayCors {
    pub origins: Vec<String>,
    pub methods: Vec<String>,
    pub headers: Vec<String>,
    pub expose: Vec<String>,
    pub credentials: bool,
    pub max_age: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GatewayBackend {
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<String>,
    pub weight: u32,
    #[serde(default)]
    pub request_headers: HeaderEdits,
    pub rewrite: Option<GatewayRewrite>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct HeaderEdits {
    pub add: BTreeMap<String, String>,
    pub set: BTreeMap<String, String>,
    pub remove: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayRedirect {
    pub scheme: Option<String>,
    pub hostname: Option<String>,
    pub port: Option<u16>,
    pub status_code: Option<u16>,
    pub path: Option<GatewayPath>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayRewrite {
    pub hostname: Option<String>,
    pub path: Option<GatewayPath>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GatewayPath {
    Full { value: String },
    Prefix { value: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PathMatch {
    Exact,
    SegmentPrefix,
}

fn hostname_matches(rule: &str, hostname: &str) -> bool {
    if let Some(suffix) = rule.strip_prefix('*') {
        hostname.ends_with(suffix) && hostname.len() > suffix.len()
    } else {
        hostname.eq_ignore_ascii_case(rule)
    }
}

impl Snapshot {
    pub fn empty() -> Self {
        Self {
            schema: 1,
            ..Default::default()
        }
    }
    pub fn revision(&self) -> String {
        hex::encode(Sha256::digest(
            serde_json::to_vec(self).expect("serializable snapshot"),
        ))
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == 1,
            "unsupported snapshot schema {}",
            self.schema
        );
        let mut names = BTreeSet::new();
        for listener in &self.listeners {
            ensure!(
                names.insert(&listener.name),
                "duplicate listener {}",
                listener.name
            );
            listener.bind.parse::<std::net::SocketAddr>()?;
            if listener.protocol == ListenerProtocol::Tcp {
                let target = listener
                    .target
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("TCP listener needs target"))?;
                ensure!(
                    self.targets.contains_key(target),
                    "unknown TCP target {target}"
                );
            }
            if matches!(
                listener.protocol,
                ListenerProtocol::Https | ListenerProtocol::Http3
            ) {
                ensure!(
                    listener.certificate.is_some() && listener.private_key.is_some(),
                    "HTTPS needs certificate and private_key"
                );
            }
        }
        for (name, target) in &self.targets {
            for policy in &target.policies {
                ensure!(
                    self.policies.contains_key(policy),
                    "unknown target policy {policy}"
                );
            }
            if let Some(command) = &target.command {
                ensure!(
                    target.kind == TargetKind::Tool
                        && !command.is_empty()
                        && !command[0].is_empty(),
                    "stdio commands require a tool target and an executable"
                );
                ensure!(
                    target.url.is_empty(),
                    "a tool target must choose an HTTP URL or a stdio command"
                );
                ensure!(
                    target.timeout_ms > 0 && target.timeout_ms <= 3_600_000,
                    "invalid tool timeout"
                );
                continue;
            }
            let url = url::Url::parse(&target.url)?;
            ensure!(
                matches!(url.scheme(), "http" | "https" | "tcp"),
                "unsupported target scheme {name}"
            );
            ensure!(
                url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "target URLs cannot contain credentials, query or fragment"
            );
            ensure!(url.host_str().is_some(), "target needs host");
            ensure!(
                target.timeout_ms > 0 && target.timeout_ms <= 3_600_000,
                "invalid target timeout"
            );
            if let Some(reference) = &target.credential {
                ensure!(
                    reference.starts_with("env:") || reference.starts_with("keyring:"),
                    "credential must reference env:NAME or keyring:NAME"
                );
            }
            ensure!(
                !target.headers.keys().any(|key| matches!(
                    key.to_ascii_lowercase().as_str(),
                    "authorization" | "x-api-key" | "cookie" | "host"
                )),
                "use credential references for authentication headers"
            );
        }
        for policy in &self.mcp_policies {
            ensure!(
                self.policies.contains_key(policy),
                "unknown MCP policy {policy}"
            );
        }
        for source in &self.recipe_sources {
            let (server, tool) = source
                .split_once("__")
                .ok_or_else(|| anyhow::anyhow!("recipe source requires server__tool"))?;
            ensure!(
                !tool.is_empty()
                    && self
                        .targets
                        .get(server)
                        .is_some_and(|target| target.kind == TargetKind::Tool),
                "unknown recipe source {source}"
            );
        }
        for (name, recipe) in &self.tool_recipes {
            ensure!(
                valid_tool_key(name) && name.len() <= 48 && !self.targets.contains_key("saved"),
                "invalid saved tool name or reserved saved target"
            );
            recipe.validate(&self.recipe_sources)?;
        }
        names.clear();
        for route in &self.routes {
            ensure!(names.insert(&route.name), "duplicate route {}", route.name);
            ensure!(
                route.prefix.starts_with('/'),
                "route prefix must begin with /"
            );
            ensure!(
                (route.target.is_some() ^ route.flow.is_some())
                    || (route.target.is_none() && route.flow.is_none() && route.gateway.is_some()),
                "route needs exactly one target or flow"
            );
            if let Some(rule) = &route.gateway {
                for backend in rule
                    .backends
                    .iter()
                    .chain(rule.mirrors.iter().map(|mirror| &mirror.backend))
                {
                    for target in backend.target.iter().chain(&backend.endpoints) {
                        ensure!(
                            self.targets.contains_key(target),
                            "unknown Gateway backend {target}"
                        );
                    }
                }
            }
            if let Some(name) = &route.target {
                ensure!(self.targets.contains_key(name), "unknown target {name}");
            }
            if let Some(name) = &route.flow {
                ensure!(self.flows.contains_key(name), "unknown flow {name}");
            }
            for policy in &route.policies {
                ensure!(
                    self.policies.contains_key(policy),
                    "unknown policy {policy}"
                );
            }
        }
        for flow in self.flows.values() {
            let mut active = BTreeSet::new();
            let mut visited = BTreeSet::new();
            self.validate_node(flow, &flow.entry, &mut active, &mut visited)?;
            ensure!(
                visited.len() == flow.nodes.len(),
                "flow contains unreachable nodes"
            );
        }
        Ok(())
    }
    fn validate_node<'a>(
        &self,
        flow: &'a Flow,
        name: &'a str,
        active: &mut BTreeSet<&'a str>,
        visited: &mut BTreeSet<&'a str>,
    ) -> Result<()> {
        ensure!(!active.contains(name), "flow cycle at {name}");
        if visited.contains(name) {
            return Ok(());
        }
        active.insert(name);
        let node = flow
            .nodes
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("unknown flow node {name}"))?;
        match node {
            FlowNode::Policy { policy, next } => {
                ensure!(
                    self.policies.contains_key(policy),
                    "unknown policy {policy}"
                );
                self.validate_node(flow, next, active, visited)?;
            }
            FlowNode::Branch {
                on_true, on_false, ..
            } => {
                self.validate_node(flow, on_true, active, visited)?;
                self.validate_node(flow, on_false, active, visited)?;
            }
            FlowNode::Proxy { target, fallback } => {
                ensure!(self.targets.contains_key(target), "unknown target {target}");
                if let Some(next) = fallback {
                    self.validate_node(flow, next, active, visited)?;
                }
            }
            FlowNode::Reject { status, .. } => {
                ensure!(
                    (400..600).contains(status),
                    "reject status must be 4xx or 5xx"
                );
            }
        }
        active.remove(name);
        visited.insert(name);
        Ok(())
    }
    pub fn route(&self, method: &str, path: &str) -> Option<&Route> {
        self.route_for_host(method, path, "")
    }

    pub fn route_for_host(&self, method: &str, path: &str, hostname: &str) -> Option<&Route> {
        self.route_for_request(method, path, hostname, None, |rule| {
            rule.headers.is_empty() && rule.query.is_empty()
        })
    }

    pub fn route_for_request(
        &self,
        method: &str,
        path: &str,
        hostname: &str,
        port: Option<u16>,
        accepts: impl Fn(&GatewayRule) -> bool,
    ) -> Option<&Route> {
        self.match_gateway_route(
            method,
            path,
            hostname,
            port,
            GatewayTransport::Http,
            accepts,
        )
    }

    pub fn stream_route(
        &self,
        port: u16,
        hostname: &str,
        transport: GatewayTransport,
    ) -> Option<&Route> {
        self.match_gateway_route("*", "/", hostname, Some(port), transport, |_| true)
    }

    pub fn gateway_listener(
        &self,
        port: Option<u16>,
        hostname: &str,
        transport: GatewayTransport,
    ) -> Option<&GatewayListener> {
        let hostname = hostname.trim_end_matches('.').to_ascii_lowercase();
        self.gateway_listeners
            .iter()
            .filter(|value| {
                Some(value.port) == port
                    && value.transport == transport
                    && value
                        .hostname
                        .as_ref()
                        .is_none_or(|rule| hostname_matches(rule, &hostname))
            })
            .max_by_key(|value| {
                value
                    .hostname
                    .as_ref()
                    .map(|rule| (!rule.starts_with('*'), rule.len()))
            })
    }

    fn match_gateway_route(
        &self,
        method: &str,
        path: &str,
        hostname: &str,
        port: Option<u16>,
        transport: GatewayTransport,
        accepts: impl Fn(&GatewayRule) -> bool,
    ) -> Option<&Route> {
        let hostname = hostname.trim_end_matches('.').to_ascii_lowercase();
        let listener = self
            .gateway_listener(port, &hostname, transport)
            .map(|listener| listener.name.as_str());
        self.routes
            .iter()
            .filter(|route| {
                if transport != GatewayTransport::Http
                    && (route.gateway.is_none() || listener.is_none())
                {
                    return false;
                }
                if let Some(rule) = &route.gateway
                    && (rule.listener.as_deref() != listener || !accepts(rule))
                {
                    return false;
                }
                let matched_path = match route.path_match {
                    Some(PathMatch::Exact) => path == route.prefix,
                    Some(PathMatch::SegmentPrefix) => {
                        let prefix = route.prefix.trim_end_matches('/');
                        path.trim_end_matches('/') == prefix
                            || path
                                .strip_prefix(prefix)
                                .is_some_and(|value| value.starts_with('/'))
                    }
                    None => path.starts_with(&route.prefix),
                };
                matched_path
                    && route.methods.iter().any(|m| m == method || m == "*")
                    && (route.hostnames.is_empty()
                        || route
                            .hostnames
                            .iter()
                            .any(|rule| hostname_matches(rule, &hostname)))
            })
            .max_by(|a, b| {
                let specificity = |route: &Route| {
                    let original_hostnames = route
                        .gateway
                        .as_ref()
                        .and_then(|rule| rule.original_hostnames.as_deref())
                        .unwrap_or(&route.hostnames);
                    let host = original_hostnames
                        .iter()
                        .filter(|rule| hostname_matches(rule, &hostname))
                        .map(|rule| (!rule.starts_with('*'), rule.len()))
                        .max()
                        .unwrap_or((false, 0));
                    (
                        host,
                        route.path_match == Some(PathMatch::Exact),
                        route.prefix.trim_end_matches('/').len(),
                        !route.methods.iter().any(|value| value == "*"),
                        route
                            .gateway
                            .as_ref()
                            .map(|rule| rule.headers.len())
                            .unwrap_or(0),
                        route
                            .gateway
                            .as_ref()
                            .map(|rule| rule.query.len())
                            .unwrap_or(0),
                    )
                };
                specificity(a)
                    .cmp(&specificity(b))
                    .then_with(|| b.name.cmp(&a.name))
            })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Decision {
    pub stage: String,
    pub verdict: String,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct FlightRecord {
    pub id: String,
    pub timestamp: i64,
    pub revision: String,
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canary_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    pub identity: String,
    pub method: String,
    pub path: String,
    pub route: Option<String>,
    pub target: Option<String>,
    pub status: u16,
    pub latency_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_microusd: u64,
    pub decisions: Vec<Decision>,
    pub replay: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<ToolCapture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_trace: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct CapturedField {
    pub kind: FieldType,
    pub fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolCapture {
    pub tool: String,
    pub arguments: BTreeMap<String, CapturedField>,
    pub outputs: BTreeMap<String, CapturedField>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    pub identity: String,
    pub name: String,
    pub expires_in_seconds: u64,
    pub budget_microusd: Option<u64>,
    pub request_limit: Option<u64>,
    #[serde(default)]
    pub routes: BTreeSet<String>,
    #[serde(default)]
    pub tools: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Task {
    pub id: String,
    pub spec: TaskSpec,
    pub expires_at: i64,
    pub revoked: bool,
    pub spent_microusd: u64,
    pub reserved_microusd: u64,
    pub requests: u64,
}

pub fn ensure_bounded_json(value: &Value) -> Result<()> {
    if serde_json::to_vec(value)?.len() > 4 * 1024 * 1024 {
        bail!("JSON exceeds 4 MiB");
    }
    Ok(())
}

pub fn snapshot_schema() -> Value {
    serde_json::to_value(schemars::schema_for!(Snapshot)).expect("serializable schema")
}
