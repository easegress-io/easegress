// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod routes;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod tunnel;

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use clap::Parser;
    tunnel::run(tunnel::Options::parse()).await
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("TUN is available on Linux and Windows")
}
