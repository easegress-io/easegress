macro_rules! ensure {
    ($condition:expr, $($message:tt)*) => {
        if !$condition { return Err(anyhow::anyhow!($($message)*).into()); }
    };
}
mod adapter;
mod admin;
mod cache;
mod canary;
pub mod desktop_tun;
pub mod discovery;
pub mod gateway_api;
mod gateway_backend_tls;
pub mod gateway_fleet;
mod gateway_http;
mod gateway_https;
mod gateway_listeners;
mod gateway_managed;
mod gateway_stream;
mod gateway_tls;
mod mcp;
mod mcp_session;
pub mod provider;
mod proxy;
mod recipes;
mod saved_tools;
mod sharing;
mod sso;
pub mod system_proxy;
mod transport;
mod twin;

use anyhow::Result;
use arc_swap::ArcSwap;
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use eg_core::{Decision, FlightRecord, FlowNode, Route, Snapshot, Target, Task, now_ms};
use eg_policy::Compiled;
use eg_storage::Storage;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

pub struct Active {
    pub snapshot: Snapshot,
    pub revision: String,
    pub compiled: Compiled,
    pub(crate) upstream_clients: std::collections::BTreeMap<String, reqwest::Client>,
}
impl Active {
    pub fn compile(snapshot: Snapshot) -> Result<Self> {
        let compiled = Compiled::new(&snapshot)?;
        let revision = snapshot.revision();
        let upstream_clients = snapshot
            .targets
            .iter()
            .filter_map(|(name, target)| {
                target.upstream_tls.as_ref().map(|settings| {
                    Ok::<_, anyhow::Error>((name.clone(), gateway_tls::http_client(settings)?))
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            snapshot,
            revision,
            compiled,
            upstream_clients,
        })
    }
}
pub struct Runtime {
    pub active: ArcSwap<Active>,
    pub storage: Arc<Storage>,
    pub client: reqwest::Client,
    pub(crate) gateway_mirrors: Arc<tokio::sync::Semaphore>,
    pub(crate) h2c_client: reqwest::Client,
    pub admin_token: String,
    capture_bodies: std::sync::atomic::AtomicBool,
    pub enterprise: bool,
    pub events: broadcast::Sender<Value>,
    pub reports: Mutex<std::collections::BTreeMap<String, Value>>,
    canary_snapshot: Mutex<Option<Arc<Active>>>,
    pub activation: Mutex<()>,
    pub config_path: Option<PathBuf>,
    pub desktop_tun: std::sync::OnceLock<desktop_tun::DesktopTun>,
    pub(crate) system_proxy: std::sync::OnceLock<system_proxy::SystemProxy>,
    pub(crate) sso: std::sync::OnceLock<sso::Sso>,
    pub(crate) shares: Mutex<sharing::Registry>,
    pub(crate) mcp_sessions: Mutex<mcp_session::Sessions>,
}
impl Runtime {
    pub fn new(
        snapshot: Snapshot,
        storage: Arc<Storage>,
        token: String,
        config_path: Option<PathBuf>,
        capture_bodies: bool,
        enterprise: bool,
    ) -> Result<Arc<Self>> {
        let active = Active::compile(snapshot)?;
        storage.save_snapshot(&active.snapshot, true)?;
        let capture_bodies =
            capture_bodies || storage.metadata("capture_bodies")?.as_deref() == Some("true");
        let (events, _) = broadcast::channel(512);
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let shares = sharing::Registry::load(&storage)?;
        let h2c_client = reqwest::Client::builder()
            .no_proxy()
            .http2_prior_knowledge()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Arc::new(Self {
            active: ArcSwap::from_pointee(active),
            storage,
            client,
            gateway_mirrors: Arc::new(tokio::sync::Semaphore::new(64)),
            h2c_client,
            admin_token: token,
            capture_bodies: std::sync::atomic::AtomicBool::new(capture_bodies),
            enterprise,
            events,
            reports: Mutex::new(Default::default()),
            canary_snapshot: Mutex::new(None),
            activation: Mutex::new(()),
            config_path,
            desktop_tun: std::sync::OnceLock::new(),
            system_proxy: std::sync::OnceLock::new(),
            sso: std::sync::OnceLock::new(),
            shares: Mutex::new(shares),
            mcp_sessions: Mutex::new(Default::default()),
        }))
    }
    pub fn enable_system_proxy(&self) -> Result<()> {
        self.system_proxy
            .set(system_proxy::SystemProxy::load(&self.storage)?)
            .map_err(|_| anyhow::anyhow!("system proxy already initialized"))
    }
    pub fn capture_bodies(&self) -> bool {
        self.capture_bodies
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn set_capture_bodies(&self, value: bool) -> Result<()> {
        self.storage
            .set_metadata("capture_bodies", if value { "true" } else { "false" })?;
        self.capture_bodies
            .store(value, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    pub fn revoke_task(&self, id: &str) -> Result<()> {
        self.storage.revoke(id)?;
        self.mcp_sessions
            .lock()
            .unwrap()
            .retain(|(_, _, task), _| task != id);
        Ok(())
    }
    pub fn activate(&self, snapshot: Snapshot, expected: &str) -> Result<String> {
        let next = Active::compile(snapshot)?;
        let _guard = self.activation.lock().unwrap();
        let current = self.active.load();
        ensure!(
            current.revision == expected,
            "active revision changed, rerun the twin against the current revision"
        );
        ensure!(
            serde_json::to_value(&current.snapshot.listeners)?
                == serde_json::to_value(&next.snapshot.listeners)?,
            "listener changes require a server restart"
        );
        if current.revision != next.revision {
            canary::end_for_revision(&self.storage, &current.revision)?;
        }
        self.storage.save_snapshot(&next.snapshot, true)?;
        let revision = next.revision.clone();
        self.active.store(Arc::new(next));
        let _ = self
            .events
            .send(json!({"kind":"snapshot","revision":revision}));
        Ok(revision)
    }
    pub fn record(&self, flight: &FlightRecord) {
        if let Err(error) = self.storage.record(flight) {
            tracing::error!(%error, "failed to persist flight record");
        }
        let _ = self.events.send(json!({"kind":"flight","flight":flight}));
    }
}

pub struct ApiError(pub StatusCode, pub String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, axum::Json(json!({"error":self.1}))).into_response()
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self(StatusCode::BAD_REQUEST, error.to_string())
    }
}
impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        Self(StatusCode::BAD_REQUEST, error.to_string())
    }
}
pub fn authentication_error(error: anyhow::Error) -> ApiError {
    if eg_storage::state_unavailable(&error) {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "task state is temporarily unavailable".into(),
        )
    } else {
        ApiError(StatusCode::UNAUTHORIZED, error.to_string())
    }
}
pub type ApiResult<T> = std::result::Result<T, ApiError>;

pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}
pub fn secret(reference: &str) -> Result<String> {
    if let Some(name) = reference.strip_prefix("env:") {
        return std::env::var(name)
            .map_err(|_| anyhow::anyhow!("credential {name} is unavailable"));
    }
    if let Some(name) = reference.strip_prefix("keyring:") {
        return keyring::Entry::new("easegress-v3", name)?
            .get_password()
            .map_err(|_| anyhow::anyhow!("credential {name} is unavailable"));
    }
    anyhow::bail!("invalid credential reference")
}

pub fn gateway_router(runtime: Arc<Runtime>) -> Router {
    if std::env::var_os("EASEGRESS_MANAGED_GATEWAY").is_some() {
        return Router::new()
            .fallback(any(proxy::handle))
            .with_state(runtime);
    }
    Router::new()
        .route(
            "/healthz",
            get(|| async { axum::Json(json!({"status":"ready"})) }),
        )
        .route("/mcp", any(mcp::handle))
        .fallback(any(proxy::handle))
        .with_state(runtime)
}
pub fn admin_router(runtime: Arc<Runtime>) -> Router {
    let protected =
        admin::routes().route_layer(middleware::from_fn_with_state(runtime.clone(), authorize));
    Router::new()
        .route(
            "/",
            get(|| async { axum::response::Html(include_str!("../../../ui/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [("content-type", "text/javascript; charset=utf-8")],
                    include_str!("../../../ui/app.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [("content-type", "text/css; charset=utf-8")],
                    include_str!("../../../ui/style.css"),
                )
            }),
        )
        .merge(sso::routes())
        .merge(protected)
        .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024))
        .with_state(runtime)
}
async fn authorize(State(runtime): State<Arc<Runtime>>, request: Request, next: Next) -> Response {
    let token = bearer(request.headers()).unwrap_or_default();
    if bool::from(token.as_bytes().ct_eq(runtime.admin_token.as_bytes())) {
        return next.run(request).await;
    }
    if let Some(sso) = runtime.sso.get()
        && let Some(session) = sso.session(request.headers())
    {
        let read = request.method() == axum::http::Method::GET
            || request.method() == axum::http::Method::HEAD;
        if !read && (!session.operator || !sso.same_origin(request.headers())) {
            return ApiError(
                StatusCode::FORBIDDEN,
                "SSO role or request origin does not allow this action".into(),
            )
            .into_response();
        }
        return next.run(request).await;
    }
    ApiError(
        StatusCode::UNAUTHORIZED,
        "admin credentials required".into(),
    )
    .into_response()
}

pub struct Plan {
    pub route: Route,
    pub targets: Vec<String>,
    pub policies: Vec<String>,
    pub decisions: Vec<Decision>,
    pub attempt_policies: Vec<Vec<String>>,
}
pub fn plan(
    active: &Active,
    method: &str,
    path: &str,
    identity: &str,
    body: &Value,
) -> Result<Plan> {
    plan_for_host(active, method, path, identity, body, "")
}
pub fn request_host<'a>(uri: &'a axum::http::Uri, headers: &'a HeaderMap) -> String {
    uri.host()
        .map(str::to_owned)
        .or_else(|| {
            headers
                .get("host")?
                .to_str()
                .ok()?
                .parse::<axum::http::uri::Authority>()
                .ok()
                .map(|value| value.host().to_owned())
        })
        .unwrap_or_default()
}
pub fn plan_for_host(
    active: &Active,
    method: &str,
    path: &str,
    identity: &str,
    body: &Value,
    hostname: &str,
) -> Result<Plan> {
    let snapshot = &active.snapshot;
    let route = snapshot
        .route_for_host(method, path, hostname)
        .ok_or_else(|| anyhow::anyhow!("no route matched"))?;
    plan_selected(active, route, method, path, identity, body)
}
pub(crate) fn plan_selected(
    active: &Active,
    route: &Route,
    method: &str,
    path: &str,
    identity: &str,
    body: &Value,
) -> Result<Plan> {
    let snapshot = &active.snapshot;
    let context = json!({"method":method,"path":path,"identity":identity,"body":body});
    let mut result = Plan {
        route: route.clone(),
        targets: Vec::new(),
        policies: route.policies.clone(),
        attempt_policies: Vec::new(),
        decisions: vec![Decision {
            stage: "route".into(),
            verdict: "match".into(),
            reason: route.name.clone(),
        }],
    };
    let mut selected = route.target.as_ref();
    if let Some(rule) = &route.gateway
        && !rule.backends.is_empty()
    {
        selected = choose_gateway_backend(rule);
    }
    if let Some(target) = selected {
        result.targets.push(target.clone());
        let mut policies = result.policies.clone();
        policies.extend(snapshot.targets[target].policies.clone());
        result.attempt_policies.push(policies);
    }
    if let Some(flow_name) = &route.flow {
        let flow = &snapshot.flows[flow_name];
        let mut node = flow.entry.as_str();
        loop {
            match &flow.nodes[node] {
                FlowNode::Policy { policy, next } => {
                    result.policies.push(policy.clone());
                    node = next;
                }
                FlowNode::Branch {
                    expression,
                    on_true,
                    on_false,
                } => {
                    let yes = active.compiled.evaluate(expression, &context)?;
                    result.decisions.push(Decision {
                        stage: node.into(),
                        verdict: yes.to_string(),
                        reason: expression.clone(),
                    });
                    node = if yes { on_true } else { on_false };
                }
                FlowNode::Proxy { target, fallback } => {
                    result.targets.push(target.clone());
                    let mut policies = result.policies.clone();
                    policies.extend(snapshot.targets[target].policies.clone());
                    result.attempt_policies.push(policies);
                    if let Some(next) = fallback {
                        node = next;
                    } else {
                        break;
                    }
                }
                FlowNode::Reject { status, message } => {
                    if result.targets.is_empty() {
                        anyhow::bail!("flow rejected request ({status}): {message}");
                    }
                    break;
                }
            }
        }
    }
    anyhow::ensure!(
        !result.targets.is_empty(),
        "Gateway route backend is unavailable"
    );
    result.policies = result.attempt_policies.first().cloned().unwrap_or_default();
    let target = &snapshot.targets[&result.targets[0]];
    let url = url::Url::parse(&target.url)?;
    active.compiled.permits(
        snapshot,
        &result.policies,
        &context,
        url.host_str().unwrap_or_default(),
        None,
        serde_json::to_vec(body)?.len(),
    )?;
    Ok(result)
}
fn choose_gateway_backend(rule: &eg_core::GatewayRule) -> Option<&String> {
    let weight: u64 = rule
        .backends
        .iter()
        .map(|backend| u64::from(backend.weight))
        .sum();
    if weight == 0 {
        return None;
    }
    let mut draw = (Uuid::new_v4().as_u128() % u128::from(weight)) as u64;
    for backend in &rule.backends {
        if draw < u64::from(backend.weight) {
            return if backend.endpoints.is_empty() {
                backend.target.as_ref()
            } else {
                let endpoint = Uuid::new_v4().as_u128() % backend.endpoints.len() as u128;
                backend.endpoints.get(endpoint as usize)
            };
        }
        draw -= u64::from(backend.weight);
    }
    None
}

pub fn authenticate(
    runtime: &Runtime,
    headers: &HeaderMap,
    required: bool,
) -> Result<Option<Task>> {
    let token = bearer(headers).or_else(|| {
        headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
    });
    match token {
        Some(token) if !required && !token.starts_with("eg_") => Ok(None),
        Some(token) => Ok(Some(runtime.storage.authenticate(token)?)),
        None => {
            ensure!(!required, "task token required");
            Ok(None)
        }
    }
}
pub fn flight(active: &Active, task: Option<&Task>, method: &str, path: &str) -> FlightRecord {
    FlightRecord {
        id: Uuid::new_v4().to_string(),
        timestamp: now_ms(),
        revision: active.revision.clone(),
        task_id: task.map(|t| t.id.clone()),
        canary_id: None,
        first_token_ms: None,
        identity: task
            .map(|t| t.spec.identity.clone())
            .unwrap_or_else(|| "anonymous".into()),
        method: method.into(),
        path: path.into(),
        route: None,
        target: None,
        status: 0,
        latency_ms: 0,
        input_tokens: 0,
        output_tokens: 0,
        cost_microusd: 0,
        decisions: vec![],
        replay: None,
        tool_call: None,
        parent_trace: None,
        error: None,
    }
}

pub async fn serve(
    runtime: Arc<Runtime>,
    admin_bind: std::net::SocketAddr,
    default_bind: std::net::SocketAddr,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    ensure!(
        admin_bind.ip().is_loopback(),
        "admin listener must bind to loopback"
    );
    if let Some(settings) = std::env::var_os("EASEGRESS_SSO_CONFIG") {
        let settings = PathBuf::from(settings);
        let sso = sso::Sso::load(&settings).await?;
        runtime
            .sso
            .set(sso)
            .map_err(|_| anyhow::anyhow!("SSO already configured"))?;
    }
    let mut servers = tokio::task::JoinSet::new();
    let admin_listener = tokio::net::TcpListener::bind(admin_bind).await?;
    let router = admin_router(runtime.clone());
    let mut admin_shutdown = shutdown.clone();
    servers.spawn(async move {
        axum::serve(admin_listener, router)
            .with_graceful_shutdown(async move {
                let _ = admin_shutdown.changed().await;
            })
            .await
            .map_err(anyhow::Error::from)
    });
    if let Some(settings) = std::env::var_os("EASEGRESS_SHARE_CONFIG") {
        let configuration = serde_yaml::from_slice(&tokio::fs::read(settings).await?)?;
        servers.spawn(sharing::serve(
            runtime.clone(),
            configuration,
            shutdown.clone(),
        ));
    }
    if runtime.system_proxy.get().is_some() {
        servers.spawn(system_proxy::serve(runtime.clone(), shutdown.clone()));
    }
    let mut listeners = runtime.active.load().snapshot.listeners.clone();
    if listeners.is_empty() {
        listeners.push(eg_core::Listener {
            name: "default".into(),
            bind: default_bind.to_string(),
            protocol: eg_core::ListenerProtocol::Http,
            target: None,
            certificate: None,
            private_key: None,
        });
    }
    for listener in listeners {
        let bind: std::net::SocketAddr = listener.bind.parse()?;
        let runtime = runtime.clone();
        let mut stop = shutdown.clone();
        let context = gateway_http::ListenerContext {
            port: listener
                .name
                .strip_prefix("gateway-port-")
                .or_else(|| listener.name.strip_prefix("gateway-udp-port-"))
                .and_then(|port| port.parse().ok())
                .unwrap_or(bind.port()),
            secure: listener.protocol == eg_core::ListenerProtocol::Https,
        };

        match listener.protocol {
            eg_core::ListenerProtocol::Http => {
                let tcp = tokio::net::TcpListener::bind(bind).await?;
                servers.spawn(async move {
                    axum::serve(tcp, gateway_router(runtime).layer(axum::Extension(context)))
                        .with_graceful_shutdown(async move {
                            let _ = stop.changed().await;
                        })
                        .await
                        .map_err(anyhow::Error::from)
                });
            }
            eg_core::ListenerProtocol::Https => {
                if runtime
                    .active
                    .load()
                    .snapshot
                    .gateway_listeners
                    .iter()
                    .any(|logical| {
                        logical.port == context.port
                            && logical.transport == eg_core::GatewayTransport::Http
                            && logical.tls.is_some()
                    })
                {
                    let tcp = tokio::net::TcpListener::bind(bind).await?;
                    servers.spawn(gateway_https::serve(runtime, tcp, context, stop));
                    continue;
                }
                let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(
                    listener.certificate.unwrap(),
                    listener.private_key.unwrap(),
                )
                .await?;
                let handle = axum_server::Handle::new();
                let shutdown_handle = handle.clone();
                tokio::spawn(async move {
                    let _ = stop.changed().await;
                    shutdown_handle.graceful_shutdown(Some(Duration::from_secs(10)));
                });
                servers.spawn(async move {
                    axum_server::bind_rustls(bind, config)
                        .handle(handle)
                        .serve(
                            gateway_router(runtime)
                                .layer(axum::Extension(context))
                                .into_make_service(),
                        )
                        .await
                        .map_err(anyhow::Error::from)
                });
            }
            eg_core::ListenerProtocol::Tcp => {
                let tcp = tokio::net::TcpListener::bind(bind).await?;
                let target_name = listener.target.unwrap();
                servers.spawn(async move {
                    loop {
                        tokio::select! {
                            _=stop.changed()=>break,
                            incoming=tcp.accept()=>{
                                let (mut downstream,_)=incoming?;
                                let active=runtime.active.load_full();
                                let target=active.snapshot.targets.get(&target_name).ok_or_else(||anyhow::anyhow!("TCP target removed"))?.clone();
                                tokio::spawn(async move {
                                    let operation=async {
                                        let url=url::Url::parse(&target.url)?;
                                        let mut upstream=tokio::net::TcpStream::connect((url.host_str().unwrap_or_default(),url.port().unwrap_or(80))).await?;
                                        tokio::io::copy_bidirectional(&mut downstream,&mut upstream).await?;
                                        Ok::<_,anyhow::Error>(())
                                    };
                                    if let Err(error)=operation.await { tracing::warn!(%error,"TCP connection ended"); }
                                });
                            }
                        }
                    }
                    Ok(())
                });
            }
            eg_core::ListenerProtocol::GatewayTcp | eg_core::ListenerProtocol::GatewayTls => {
                let transport = if listener.protocol == eg_core::ListenerProtocol::GatewayTcp {
                    eg_core::GatewayTransport::Tcp
                } else {
                    eg_core::GatewayTransport::Tls
                };
                let tcp = tokio::net::TcpListener::bind(bind).await?;
                servers.spawn(gateway_stream::tcp(
                    runtime,
                    tcp,
                    context.port,
                    transport,
                    stop,
                ));
            }
            eg_core::ListenerProtocol::GatewayUdp => {
                let udp = tokio::net::UdpSocket::bind(bind).await?;
                servers.spawn(gateway_stream::udp(runtime, udp, context.port, stop));
            }
            eg_core::ListenerProtocol::Http3 => {
                servers.spawn(transport::http3(
                    runtime,
                    bind,
                    listener.certificate.unwrap(),
                    listener.private_key.unwrap(),
                    stop,
                ));
            }
        }
    }
    let mut session_shutdown = shutdown.clone();
    let session_runtime = runtime.clone();
    servers.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {_=session_shutdown.changed()=>break,_=interval.tick()=>{}}
            let active = session_runtime.active.load();
            let now = now_ms();
            session_runtime.mcp_sessions.lock().unwrap().retain(
                |(revision, _, _), (expires, _)| *expires > now && *revision == active.revision,
            );
        }
        Ok(())
    });
    if let Some(path) = &runtime.config_path {
        let path = path.clone();
        let runtime = runtime.clone();
        tokio::spawn(async move {
            let mut last = tokio::fs::read(&path).await.unwrap_or_default();
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            loop {
                ticker.tick().await;
                let Ok(bytes) = tokio::fs::read(&path).await else {
                    continue;
                };
                if bytes == last {
                    continue;
                }
                last = bytes.clone();
                let operation = || -> Result<()> {
                    let snapshot: Snapshot = serde_yaml::from_slice(&bytes)?;
                    if runtime.enterprise {
                        Active::compile(snapshot.clone())?;
                        runtime.storage.save_snapshot(&snapshot, false)?;
                        return Ok(());
                    }
                    let expected = runtime.active.load().revision.clone();
                    let revision = snapshot.revision();
                    runtime.activate(snapshot, &expected)?;
                    runtime.storage.set_metadata("source_revision", &revision)?;
                    Ok(())
                };
                if let Err(error) = operation() {
                    let _ = runtime
                        .events
                        .send(json!({"kind":"config_error","error":error.to_string()}));
                    tracing::warn!(%error,"configuration kept last valid revision");
                }
            }
        });
    }
    tokio::select! {
        _=shutdown.changed()=>{
            if let Ok(result)=tokio::time::timeout(Duration::from_secs(12),async {
                while let Some(result)=servers.join_next().await {result??;}
                Ok::<(),anyhow::Error>(())
            }).await { result?; }
        },
        result=servers.join_next()=>{ if let Some(result)=result { result??; } }
    }
    servers.abort_all();
    Ok(())
}
