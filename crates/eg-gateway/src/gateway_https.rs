// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::*;
use anyhow::Context;
use eg_core::GatewayTransport;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use std::collections::BTreeMap;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

#[derive(Clone)]
pub(crate) struct TlsListener(String);

async fn connect(
    runtime: Arc<Runtime>,
    stream: TcpStream,
    context: gateway_http::ListenerContext,
    configs: Arc<BTreeMap<String, Arc<rustls::ServerConfig>>>,
) -> Result<()> {
    let handshake = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream),
    )
    .await??;
    let active = runtime.active.load();
    let name = active
        .snapshot
        .gateway_listener(
            Some(context.port),
            handshake.client_hello().server_name().unwrap_or_default(),
            GatewayTransport::Http,
        )
        .map(|listener| listener.name.clone())
        .context("no HTTPS listener matched the server name")?;
    let config = configs
        .get(&name)
        .context("HTTPS listener has no certificate")?
        .clone();
    drop(active);
    let stream =
        tokio::time::timeout(Duration::from_secs(10), handshake.into_stream(config)).await??;
    let router = gateway_router(runtime)
        .layer(axum::Extension(context))
        .layer(axum::Extension(TlsListener(name)));
    let builder = Builder::new(TokioExecutor::new());
    builder
        .serve_connection_with_upgrades(TokioIo::new(stream), TowerToHyperService::new(router))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))
}

pub(crate) async fn serve(
    runtime: Arc<Runtime>,
    listener: TcpListener,
    context: gateway_http::ListenerContext,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let active = runtime.active.load_full();
    let configs = active
        .snapshot
        .gateway_listeners
        .iter()
        .filter(|listener| {
            listener.port == context.port && listener.transport == GatewayTransport::Http
        })
        .filter_map(|listener| {
            listener.tls.as_ref().map(|tls| {
                crate::gateway_tls::server_config(tls, listener.frontend_validation.as_ref())
                    .map(|config| (listener.name.clone(), Arc::new(config)))
            })
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let configs = Arc::new(configs);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            incoming = listener.accept() => {
                let (stream,_) = incoming?;
                if connections.len() < 4096 {
                    connections.spawn(connect(runtime.clone(),stream,context,configs.clone()));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn misdirected(active: &Active, request: &Request) -> bool {
    let Some(negotiated) = request.extensions().get::<TlsListener>() else {
        return false;
    };
    let Some(context) = request.extensions().get::<gateway_http::ListenerContext>() else {
        return false;
    };
    let host = request_host(request.uri(), request.headers());
    active
        .snapshot
        .gateway_listener(Some(context.port), &host, GatewayTransport::Http)
        .is_some_and(|listener| listener.name != negotiated.0)
}
