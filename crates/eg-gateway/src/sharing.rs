use crate::*;
use axum::{Json, extract::Path, http::HeaderValue, routing::post};
use base64::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    bind: std::net::SocketAddr,
    /// Domain covered by a provisioned wildcard certificate, such as preview.example.org.
    domain: String,
    public_port: Option<u16>,
    certificate: PathBuf,
    private_key: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
struct Share {
    id: String,
    name: String,
    upstream: std::net::SocketAddr,
    password_hash: String,
    expires_at: i64,
}

#[derive(Default)]
pub struct Registry {
    entries: BTreeMap<String, Share>,
    listener: Option<Listener>,
}

impl Registry {
    pub fn load(storage: &Storage) -> Result<Self> {
        let entries = storage
            .metadata("https_shares")?
            .map(|body| serde_json::from_str(&body))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            entries,
            listener: None,
        })
    }

    fn persist(&mut self, storage: &Storage, entries: BTreeMap<String, Share>) -> Result<()> {
        storage.set_metadata("https_shares", &serde_json::to_string(&entries)?)?;
        self.entries = entries;
        Ok(())
    }

    fn public_url(&self, id: &str) -> Option<String> {
        let listener = self.listener.as_ref()?;
        let port = listener.public_port.unwrap_or(listener.bind.port());
        let authority = if port == 443 {
            format!("{id}.{}", listener.domain)
        } else {
            format!("{id}.{}:{port}", listener.domain)
        };
        Some(format!("https://{authority}/"))
    }
}

pub fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/api/shares", get(list).post(create))
        .route("/api/shares/{id}/revoke", post(revoke))
}

async fn list(State(runtime): State<Arc<Runtime>>) -> Json<Value> {
    let registry = runtime.shares.lock().unwrap();
    let shares: Vec<_> = registry.entries.values().filter(|item| item.expires_at > now_ms())
        .map(|item| json!({"id":item.id,"name":item.name,"expires_at":item.expires_at,"url":registry.public_url(&item.id)})).collect();
    Json(json!({"available":registry.listener.is_some(),"shares":shares}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    local_port: u16,
    ttl_seconds: i64,
}

async fn create(
    State(runtime): State<Arc<Runtime>>,
    Json(input): Json<Create>,
) -> ApiResult<Json<Value>> {
    ensure!(
        !runtime.enterprise,
        "desktop sharing uses a local workspace"
    );
    ensure!(
        input.local_port > 0 && !matches!(input.local_port, 19080 | 19081),
        "select a separate local service port"
    );
    ensure!(
        (1..=86_400).contains(&input.ttl_seconds),
        "share lifetime must be between 1 second and 24 hours"
    );
    ensure!(
        !input.name.trim().is_empty() && input.name.len() <= 120,
        "a short share name is required"
    );
    let mut registry = runtime.shares.lock().unwrap();
    ensure!(
        registry
            .listener
            .as_ref()
            .is_some_and(|listener| listener.bind.port() != input.local_port),
        "HTTPS share listener unavailable or points to itself"
    );
    let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let id = format!("s{}", Uuid::new_v4().simple());
    let share = Share {
        id: id.clone(),
        name: input.name,
        upstream: ([127, 0, 0, 1], input.local_port).into(),
        password_hash: eg_storage::token_hash(&password),
        expires_at: now_ms() + input.ttl_seconds * 1_000,
    };
    let mut entries = registry.entries.clone();
    entries.retain(|_, item| item.expires_at > now_ms());
    ensure!(entries.len() < 100, "active share limit reached");
    entries.insert(id.clone(), share.clone());
    registry.persist(&runtime.storage, entries)?;
    Ok(Json(
        json!({"id":id,"url":registry.public_url(&id),"username":"guest","password":password,"expires_at":share.expires_at}),
    ))
}

async fn revoke(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let mut registry = runtime.shares.lock().unwrap();
    let mut entries = registry.entries.clone();
    ensure!(entries.remove(&id).is_some(), "share does not exist");
    registry.persist(&runtime.storage, entries)?;
    Ok(Json(json!({"revoked":true})))
}

pub async fn serve(
    runtime: Arc<Runtime>,
    mut listener: Listener,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    listener.domain = listener.domain.to_ascii_lowercase();
    ensure!(
        listener.bind.port() != 0,
        "share listener needs a fixed port"
    );
    let hostname = url::Url::parse(&format!("https://{}", listener.domain))?;
    ensure!(
        hostname.host_str() == Some(listener.domain.as_str())
            && listener.domain.contains('.')
            && hostname.path() == "/"
            && hostname.username().is_empty(),
        "share domain must be a bare DNS name"
    );
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(
        &listener.certificate,
        &listener.private_key,
    )
    .await?;
    let handle = axum_server::Handle::new();
    let stop = handle.clone();
    let bind = listener.bind;
    let socket = std::net::TcpListener::bind(bind)?;
    socket.set_nonblocking(true)?;
    runtime.shares.lock().unwrap().listener = Some(listener);
    tokio::spawn(async move {
        let _ = shutdown.changed().await;
        stop.graceful_shutdown(Some(Duration::from_secs(5)));
    });
    let router = Router::new().fallback(any(relay)).with_state(runtime);
    axum_server::from_tcp_rustls(socket, tls)?
        .handle(handle)
        .serve(router.into_make_service())
        .await?;
    Ok(())
}

async fn relay(State(runtime): State<Arc<Runtime>>, request: Request) -> ApiResult<Response> {
    let authority = request
        .uri()
        .authority()
        .map(|authority| authority.host().to_string())
        .or_else(|| {
            request
                .headers()
                .get("host")?
                .to_str()
                .ok()?
                .parse::<axum::http::uri::Authority>()
                .ok()
                .map(|authority| authority.host().to_string())
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    let share = {
        let registry = runtime.shares.lock().unwrap();
        let listener = registry
            .listener
            .as_ref()
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "share not found".into()))?;
        let suffix = format!(".{}", listener.domain);
        let id = authority.strip_suffix(&suffix).unwrap_or_default();
        registry
            .entries
            .get(id)
            .filter(|item| item.expires_at > now_ms())
            .cloned()
    }
    .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "share not found or expired".into()))?;
    let authenticated = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Basic "))
        .and_then(|value| BASE64_STANDARD.decode(value).ok())
        .and_then(|value| String::from_utf8(value).ok())
        .and_then(|value| value.strip_prefix("guest:").map(eg_storage::token_hash))
        .is_some_and(|hash| bool::from(hash.as_bytes().ct_eq(share.password_hash.as_bytes())));
    if !authenticated {
        return Ok((
            StatusCode::UNAUTHORIZED,
            [
                ("www-authenticate", "Basic realm=\"Easegress HTTPS share\""),
                ("cache-control", "no-store"),
            ],
        )
            .into_response());
    }
    if request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let path = request
        .uri()
        .path_and_query()
        .map(|path| path.as_str())
        .unwrap_or("/");
    ensure!(
        path.starts_with('/') && !path.starts_with("//"),
        "invalid share path"
    );
    let target = format!("http://{}{}", share.upstream, path);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(anyhow::Error::from)?;
    let mut upstream = client.request(request.method().clone(), target);
    for name in [
        "accept",
        "accept-language",
        "if-none-match",
        "if-modified-since",
        "range",
    ] {
        if let Some(value) = request.headers().get(name) {
            upstream = upstream.header(name, value);
        }
    }
    let response = upstream
        .send()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "local service unavailable".into()))?;
    let mut result = Response::builder()
        .status(response.status())
        .header("cache-control", "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff");
    for name in [
        "content-type",
        "content-length",
        "content-range",
        "accept-ranges",
        "last-modified",
        "etag",
    ] {
        if let Some(value) = response.headers().get(name) {
            result = result.header(name, value);
        }
    }
    if let Some(location) = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        && !location.starts_with("//")
        && !location.contains(':')
        && !location.contains('\\')
    {
        result = result.header("location", location);
    }
    let mut response = result
        .body(Body::from_stream(response.bytes_stream()))
        .map_err(anyhow::Error::from)?;
    response
        .headers_mut()
        .insert("x-easegress-share", HeaderValue::from_static("preview"));
    Ok(response)
}
