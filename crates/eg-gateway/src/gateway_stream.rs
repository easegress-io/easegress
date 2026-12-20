// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::*;
use anyhow::Context;
use eg_core::GatewayTransport;
use std::{collections::HashMap, net::SocketAddr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, watch},
    task::JoinSet,
};

fn backend<'a>(
    active: &'a Active,
    port: u16,
    hostname: &str,
    transport: GatewayTransport,
) -> Result<(&'a Target, (String, u16))> {
    let rule = active
        .snapshot
        .stream_route(port, hostname, transport)
        .and_then(|route| route.gateway.as_ref())
        .context("no matching stream route")?;
    let selected = choose_gateway_backend(rule).context("stream backend is unavailable")?;
    let target = &active.snapshot.targets[selected];
    if let Some(tls) = &target.upstream_tls {
        return Ok((target, (tls.address.ip().to_string(), tls.address.port())));
    }
    let url = url::Url::parse(&target.url)?;
    let host = match url.host().context("stream backend host missing")? {
        url::Host::Domain(value) => value.to_owned(),
        url::Host::Ipv4(value) => value.to_string(),
        url::Host::Ipv6(value) => value.to_string(),
    };
    Ok((
        target,
        (
            host,
            url.port_or_known_default()
                .context("stream backend port missing")?,
        ),
    ))
}

pub async fn tcp(
    runtime: Arc<Runtime>,
    listener: TcpListener,
    port: u16,
    transport: GatewayTransport,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut tls = HashMap::new();
    for logical in &runtime.active.load_full().snapshot.gateway_listeners {
        if logical.port == port
            && logical.transport == transport
            && let Some(cert) = &logical.tls
        {
            let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(
                &cert.certificate,
                &cert.private_key,
            )
            .await?;
            tls.insert(logical.name.clone(), config.get_inner());
        }
    }
    let tls = Arc::new(tls);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            incoming = listener.accept() => {
                let (downstream, _) = incoming?;
                if connections.len() < 4096 {
                    connections.spawn(forward_tcp(runtime.clone(), downstream, port, transport, tls.clone()));
                }
            }
        }
    }
    Ok(())
}

async fn forward_tcp(
    runtime: Arc<Runtime>,
    mut downstream: TcpStream,
    port: u16,
    transport: GatewayTransport,
    tls: Arc<HashMap<String, Arc<rustls::ServerConfig>>>,
) -> Result<()> {
    let (hostname, prefix) = if transport == GatewayTransport::Tls {
        tokio::time::timeout(Duration::from_secs(5), client_hello(&mut downstream)).await??
    } else {
        (String::new(), Vec::new())
    };
    let active = runtime.active.load_full();
    let (target, address) = backend(&active, port, &hostname, transport)?;
    let config = active
        .snapshot
        .gateway_listener(Some(port), &hostname, transport)
        .and_then(|logical| tls.get(&logical.name));
    let mut upstream =
        tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(address)).await??;
    if let Some(config) = config {
        let (read, write) = downstream.into_split();
        let initial = std::io::Cursor::new(prefix).chain(read);
        let stream = tokio::io::join(initial, write);
        let mut downstream = tokio::time::timeout(
            Duration::from_secs(5),
            tokio_rustls::TlsAcceptor::from(config.clone()).accept(stream),
        )
        .await??;
        if let Some(settings) = &target.upstream_tls {
            let tls = crate::gateway_tls::client_config(settings)?;
            let name = rustls::pki_types::ServerName::try_from(settings.hostname.clone())?;
            let mut upstream = tokio::time::timeout(
                Duration::from_secs(10),
                tokio_rustls::TlsConnector::from(Arc::new(tls)).connect(name, upstream),
            )
            .await??;
            tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await?;
        } else {
            tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await?;
        }
    } else {
        upstream.write_all(&prefix).await?;
        tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await?;
    }
    Ok(())
}

async fn client_hello(stream: &mut TcpStream) -> Result<(String, Vec<u8>)> {
    let mut acceptor = rustls::server::Acceptor::default();
    let mut received = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let count = stream.read(&mut buffer).await?;
        ensure!(
            count > 0 && received.len() + count < 131_072,
            "incomplete TLS ClientHello"
        );
        received.extend_from_slice(&buffer[..count]);
        acceptor.read_tls(&mut &buffer[..count])?;
        if let Some(hello) = acceptor.accept().map_err(|(error, _)| error)? {
            let hostname = hello
                .client_hello()
                .server_name()
                .unwrap_or_default()
                .to_owned();
            return Ok((hostname, received));
        }
    }
}

pub async fn udp(
    runtime: Arc<Runtime>,
    listener: UdpSocket,
    port: u16,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let socket = Arc::new(listener);
    let mut tasks = JoinSet::new();
    let mut flows = HashMap::<SocketAddr, mpsc::Sender<Vec<u8>>>::new();
    let mut datagram = vec![0; 65_536];
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            completed = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Ok(peer)) = completed {
                    flows.remove(&peer);
                }
            }
            received = socket.recv_from(&mut datagram) => {
                let (length, peer) = received?;
                if let Some(sender) = flows.get(&peer) {
                    let _ = sender.try_send(datagram[..length].to_vec());
                } else if flows.len() < 512
                    && let Ok((_,target)) = backend(&runtime.active.load(), port, "", GatewayTransport::Udp)
                {
                    let (sender, receiver) = mpsc::channel(4);
                    let _ = sender.try_send(datagram[..length].to_vec());
                    flows.insert(peer, sender);
                    let listener = socket.clone();
                    tasks.spawn(async move {
                        let _ = forward_udp(listener, target, peer, receiver).await;
                        peer
                    });
                }
            }
        }
    }
    Ok(())
}

async fn forward_udp(
    listener: Arc<UdpSocket>,
    target: (String, u16),
    peer: SocketAddr,
    mut incoming: mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    let addresses =
        tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host(target)).await??;
    let endpoint = addresses
        .into_iter()
        .next()
        .context("stream backend did not resolve")?;
    let bind = if endpoint.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let upstream = UdpSocket::bind(bind).await?;
    upstream.connect(endpoint).await?;
    let mut datagram = vec![0; 65_536];
    loop {
        tokio::select! {
            next = incoming.recv() => {
                let Some(next) = next else { return Ok(()); };
                upstream.send(&next).await?;
            }
            received = upstream.recv(&mut datagram) => {
                listener.send_to(&datagram[..received?], peer).await?;
            }
            _ = tokio::time::sleep(Duration::from_secs(30)) => return Ok(()),
        }
    }
}
