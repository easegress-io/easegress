// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::*;
use anyhow::Context;
use axum::{Json, routing::post};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

type Launch = dyn Fn(Vec<String>) -> Result<()> + Send + Sync;

pub struct DesktopTun {
    launch: Arc<Launch>,
    state: Arc<Mutex<Session>>,
}

struct Session {
    status: Value,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(serde::Deserialize)]
struct Start {
    proxy: String,
    routes: Vec<ipnet::IpNet>,
}

impl DesktopTun {
    pub fn new(launch: impl Fn(Vec<String>) -> Result<()> + Send + Sync + 'static) -> Self {
        Self {
            launch: Arc::new(launch),
            state: Arc::new(Mutex::new(Session {
                status: json!({"state":"idle"}),
                stop: None,
            })),
        }
    }

    pub fn stop(&self) {
        let mut session = self.state.lock().unwrap();
        if let Some(stop) = session.stop.take() {
            session.status = json!({"state":"restoring"});
            let _ = stop.send(());
        }
    }
}

pub(crate) fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/api/desktop-tun", get(status).post(start))
        .route("/api/desktop-tun/restore", post(restore))
}

async fn status(State(runtime): State<Arc<Runtime>>) -> Json<Value> {
    Json(
        runtime
            .desktop_tun
            .get()
            .map_or(json!({"state":"unavailable"}), |tun| {
                tun.state.lock().unwrap().status.clone()
            }),
    )
}

async fn start(
    State(runtime): State<Arc<Runtime>>,
    Json(request): Json<Start>,
) -> ApiResult<Json<Value>> {
    let tun = runtime.desktop_tun.get().ok_or(ApiError(
        StatusCode::NOT_FOUND,
        "transparent routing is available from the installed desktop app".into(),
    ))?;
    let proxy = url::Url::parse(&request.proxy).map_err(anyhow::Error::from)?;
    ensure!(
        matches!(proxy.scheme(), "http" | "socks5")
            && proxy.port_or_known_default().is_some()
            && proxy.username().is_empty()
            && proxy.password().is_none()
            && matches!(proxy.path(), "" | "/")
            && proxy.query().is_none()
            && proxy.fragment().is_none(),
        "enter a numeric HTTP CONNECT or SOCKS5 address without credentials"
    );
    let ip = match proxy.host() {
        Some(url::Host::Ipv4(ip)) => std::net::IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => std::net::IpAddr::V6(ip),
        _ => {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "enter an IPv4 or IPv6 proxy address".into(),
            ));
        }
    };
    let endpoint_port = proxy
        .port_or_known_default()
        .context("enter a proxy port")?;
    let proxy = format!(
        "{}://{}",
        proxy.scheme(),
        std::net::SocketAddr::new(ip, endpoint_port)
    );
    ensure!(
        (1..=64).contains(&request.routes.len()),
        "enter between 1 and 64 destination CIDRs"
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(anyhow::Error::from)?;
    let endpoint = listener.local_addr().map_err(anyhow::Error::from)?;
    let key = Uuid::new_v4().simple().to_string();
    let (stop, cancelled) = tokio::sync::oneshot::channel();
    {
        let mut session = tun.state.lock().unwrap();
        if !matches!(session.status["state"].as_str(), Some("idle" | "failed")) {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "A TUN session already exists".into(),
            ));
        }
        session.status = json!({"state":"starting"});
        session.stop = Some(stop);
    }
    let mut args = vec![
        "--proxy".into(),
        proxy,
        "--desktop-control".into(),
        endpoint.to_string(),
        "--desktop-key".into(),
        key.clone(),
    ];
    for route in request.routes {
        args.extend(["--route".into(), route.trunc().to_string()]);
    }
    let launch = tun.launch.clone();
    let state = tun.state.clone();
    tokio::spawn(async move {
        let result = operate(listener, key, args, launch, cancelled, &state).await;
        let mut state = state.lock().unwrap();
        state.stop = None;
        state.status = match result {
            Ok(()) => json!({"state":"idle"}),
            Err(error) => json!({"state":"failed","error":error.to_string()}),
        };
    });
    Ok(Json(json!({"state":"starting"})))
}

async fn restore(State(runtime): State<Arc<Runtime>>) -> Json<Value> {
    if let Some(tun) = runtime.desktop_tun.get() {
        tun.stop();
    }
    status(State(runtime)).await
}

async fn operate(
    listener: tokio::net::TcpListener,
    key: String,
    args: Vec<String>,
    launch: Arc<Launch>,
    mut cancelled: tokio::sync::oneshot::Receiver<()>,
    state: &Mutex<Session>,
) -> Result<()> {
    let mut launch_result = tokio::task::spawn_blocking(move || launch(args));
    let authenticate = async {
        loop {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            let mut token = vec![0; key.len() + 1];
            if tokio::time::timeout(Duration::from_secs(1), socket.read_exact(&mut token))
                .await
                .is_ok_and(|read| read.is_ok())
                && token.last() == Some(&b'\n')
                && bool::from(token[..key.len()].ct_eq(key.as_bytes()))
            {
                socket.get_mut().write_all(&[1]).await?;
                return Ok::<_, anyhow::Error>(socket.into_inner());
            }
        }
    };
    let mut socket = tokio::select! {
        _ = &mut cancelled => return Ok(()),
        error = &mut launch_result => {
            error??;
            tokio::select! {
                _ = &mut cancelled => return Ok(()),
                socket = tokio::time::timeout(Duration::from_secs(150), authenticate) => {
                    socket.context("TUN helper did not start. Check the administrator prompt.")??
                },
            }
        },
    };
    let (reader, mut writer) = socket.split();
    let mut lines = BufReader::new(reader).lines();
    let ready = tokio::select! {
        _ = &mut cancelled => false,
        line = tokio::time::timeout(Duration::from_secs(150), lines.next_line()) => {
            let line = line.context("TUN adapter setup timed out")??.context("TUN helper exited during setup")?;
            if let Some(error) = line.strip_prefix("ERROR ") { anyhow::bail!("{error}"); }
            let name = line.strip_prefix("READY ").context("invalid TUN helper status")?;
            let mut session = state.lock().unwrap();
            if session.stop.is_some() {
                session.status = json!({"state":"active","adapter":name});
                true
            } else {
                false
            }
        },
    };
    if ready {
        tokio::select! {
            _ = &mut cancelled => {}
            line = lines.next_line() => {
                let line = line?.unwrap_or_else(|| "TUN helper disconnected".into());
                anyhow::bail!("{}", line.strip_prefix("ERROR ").unwrap_or(&line));
            }
        }
    }
    writer.shutdown().await?;
    let restored = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
        .await
        .context("TUN did not confirm restoration")??;
    ensure!(
        restored.as_deref() == Some("RESTORED"),
        "TUN helper did not confirm route restoration"
    );
    Ok(())
}
