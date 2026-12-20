// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result, ensure};
use clap::Parser;
use ipnet::IpNet;
use std::{
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tun::AbstractDevice;

#[derive(Parser)]
#[command(version, about = "Send selected IP traffic through a user-space TUN")]
pub struct Options {
    /// A reachable SOCKS5 endpoint, or an HTTP CONNECT endpoint for TCP traffic.
    #[arg(long, env = "EASEGRESS_TUN_PROXY", hide_env_values = true)]
    proxy: String,
    /// Destination CIDR to take over. Repeat to capture additional ranges.
    #[arg(long, required = true)]
    route: Vec<IpNet>,
    /// Signed Wintun DLL. Defaults to wintun.dll next to eg-tun.exe.
    #[cfg(windows)]
    #[arg(long)]
    wintun: Option<PathBuf>,
    /// Create this new file after all routes are installed. Removed on graceful exit.
    #[arg(long)]
    ready_file: Option<PathBuf>,
    /// Stop when this file is created by the supervising process.
    #[arg(long)]
    stop_file: Option<PathBuf>,
    #[arg(long, hide = true, requires = "desktop_key", conflicts_with_all = ["stop_file", "ready_file"])]
    desktop_control: Option<std::net::SocketAddr>,
    #[arg(long, hide = true, requires = "desktop_control")]
    desktop_key: Option<String>,
}

struct ReadyFile(Option<PathBuf>);
impl ReadyFile {
    fn publish(path: Option<PathBuf>, name: &str) -> Result<Self> {
        if let Some(path) = &path {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            writeln!(file, "{name}")?;
        }
        Ok(Self(path))
    }
}
impl Drop for ReadyFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub async fn run(options: Options) -> Result<()> {
    let mut control = if let Some(endpoint) = options.desktop_control {
        ensure!(
            endpoint.ip().is_loopback(),
            "desktop control must use loopback"
        );
        let mut stream = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::net::TcpStream::connect(endpoint),
        )
        .await??;
        stream
            .write_all(
                format!("{}\n", options.desktop_key.as_deref().unwrap_or_default()).as_bytes(),
            )
            .await?;
        let mut permission = [0u8];
        tokio::time::timeout(Duration::from_secs(4), stream.read_exact(&mut permission)).await??;
        ensure!(permission == [1], "desktop control declined the session");
        Some(stream)
    } else {
        None
    };
    let (signal, stopped) = tokio::sync::watch::channel(false);
    let result = if let Some(stream) = control.as_mut() {
        let (mut reader, mut writer) = stream.split();
        let monitor = async {
            let _ = reader.read(&mut [0u8]).await;
            let _ = signal.send(true);
        };
        let operation = async {
            let result = run_tunnel(options, Some(&mut writer), stopped).await;
            if let Err(error) = &result {
                let line = error.to_string().replace(['\r', '\n'], " ");
                let _ = writer.write_all(format!("ERROR {line}\n").as_bytes()).await;
            } else {
                writer.write_all(b"RESTORED\n").await?;
            }
            result
        };
        tokio::pin!(operation);
        tokio::select! {
            result = &mut operation => result,
            _ = monitor => operation.await,
        }
    } else {
        run_tunnel(options, None, stopped).await
    };
    result
}

async fn run_tunnel(
    options: Options,
    mut control: Option<&mut tokio::net::tcp::WriteHalf<'_>>,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    ensure!(
        options.stop_file.as_ref().is_none_or(|path| !path.exists()),
        "stop file already exists"
    );
    let proxy = tun2proxy::ProxyParameters::try_from(options.proxy.as_str()).map_err(|_| {
        anyhow::anyhow!("invalid proxy URL; use a numeric address and supported protocol")
    })?;
    ensure!(
        matches!(
            proxy.proxy_type,
            tun2proxy::ProxyType::Socks5 | tun2proxy::ProxyType::Http
        ),
        "proxy must support SOCKS5 or HTTP CONNECT"
    );
    let endpoint = proxy.addr.as_ref().context("proxy endpoint is missing")?;
    let upstream = std::net::SocketAddr::try_from(endpoint)
        .map_err(|_| anyhow::anyhow!("proxy endpoint needs a numeric IP"))?
        .ip();
    ensure!(
        !upstream.is_unspecified() && !upstream.is_multicast(),
        "proxy needs a reachable unicast endpoint"
    );
    let networks = route_plan(&options.route, upstream)?;
    let capture_v6 = networks.iter().any(|route| matches!(route, IpNet::V6(_)));
    let id = uuid::Uuid::new_v4();
    let name = format!("egtn{}", &id.simple().to_string()[..10]);
    let mtu = 1500;
    let mut config = tun::Configuration::default();
    config
        .tun_name(&name)
        .address((198, 18, 0, 1))
        .netmask((255, 255, 255, 252))
        .mtu(mtu)
        .up();
    #[cfg(windows)]
    {
        let dll = options
            .wintun
            .map(Ok)
            .unwrap_or_else(|| {
                let executable = std::env::current_exe()?;
                Ok::<_, std::io::Error>(executable.with_file_name("wintun.dll"))
            })?
            .canonicalize()
            .context("a signed wintun.dll is required")?;
        config.platform_config(|platform| {
            platform.device_guid(id.as_u128());
            platform.wintun_file(dll.into_os_string());
        });
    }
    let device = tun::create_as_async(&config)
        .context("create temporary TUN adapter with administrator privileges")?;
    let name = device.tun_name()?;
    let index = device.tun_index()?;
    // Destroying the owned non-persistent adapter also removes its on-link routes.
    let routes = crate::routes::Installed::apply(&name, index, capture_v6, &networks)?;
    let shutdown = tun2proxy::CancellationToken::new();
    let args = tun2proxy::Args {
        proxy,
        setup: false, // This command owns its routes and leaves global DNS and metrics alone.
        ipv6_enabled: capture_v6,
        mtu,
        exit_on_fatal_error: true,
        ..Default::default()
    };
    let _ready = ReadyFile::publish(options.ready_file, &name)?;
    if let Some(control) = control.as_mut() {
        if *stopped.borrow() {
            return Ok(());
        }
        control
            .write_all(format!("READY {name}\n").as_bytes())
            .await?;
    }
    println!("TUN {name} ready with {} owned routes", networks.len());
    let signal = shutdown.clone();
    let stop = tokio::spawn(async move {
        let result = tokio::select! {
            result = stop_requested(options.stop_file.as_deref()) => result,
            _ = stopped.wait_for(|stop| *stop) => Ok(()),
        };
        if let Err(error) = result {
            eprintln!("TUN stop listener: {error}");
        }
        signal.cancel();
    });
    let result = tun2proxy::run(device, mtu, args, shutdown).await;
    stop.abort();
    routes.remove();
    result.context("TUN packet loop")?;
    Ok(())
}

async fn stop_requested(path: Option<&Path>) -> Result<()> {
    let file = async {
        match path {
            Some(path) => {
                while !path.exists() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
            None => std::future::pending::<()>().await,
        }
    };
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = term.recv() => {}
            _ = file => {}
        }
    }
    #[cfg(windows)]
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = file => {}
    }
    Ok(())
}

fn route_plan(routes: &[IpNet], upstream: IpAddr) -> Result<Vec<IpNet>> {
    let requested = IpNet::aggregate(&routes.iter().map(IpNet::trunc).collect::<Vec<_>>());
    ensure!(
        !requested.is_empty() && requested.len() <= 64,
        "choose up to 64 destination ranges"
    );
    let mut selected = Vec::new();
    let mut pending = requested;
    while let Some(route) = pending.pop() {
        if route.prefix_len() == 0 || route.contains(&upstream) {
            if route.prefix_len() == route.max_prefix_len() {
                continue; // Keep the proxy's control connection on the original network.
            }
            pending.extend(route.subnets(route.prefix_len() + 1)?);
        } else {
            selected.push(route);
        }
    }
    ensure!(
        !selected.is_empty(),
        "no destinations remain after excluding the proxy address"
    );
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splits_default_route_without_claiming_the_upstream() {
        let proxy = "192.0.2.7".parse().unwrap();
        let result = route_plan(&["0.0.0.0/0".parse().unwrap()], proxy).unwrap();
        assert!(
            result
                .iter()
                .all(|route| route.prefix_len() > 0 && !route.contains(&proxy))
        );
        assert!(
            result
                .iter()
                .any(|route| route.contains(&"192.0.2.6".parse::<IpAddr>().unwrap()))
        );
        assert!(
            result
                .iter()
                .any(|route| route.contains(&"203.0.113.9".parse::<IpAddr>().unwrap()))
        );
    }
}
