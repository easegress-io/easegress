// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result, ensure};
use ipnet::IpNet;

pub struct Installed {
    name: String,
    index: i32,
    networks: Vec<IpNet>,
}

impl Installed {
    pub fn apply(name: &str, index: i32, ipv6: bool, networks: &[IpNet]) -> Result<Self> {
        let mut guard = Self {
            name: name.into(),
            index,
            networks: Vec::new(),
        };
        if ipv6 {
            configure_v6(name)?;
        }
        for route in networks {
            guard
                .change(route, true)
                .with_context(|| format!("add owned TUN route {route}"))?;
            guard.networks.push(*route);
        }
        Ok(guard)
    }

    pub fn remove(mut self) {
        self.clear();
    }

    fn clear(&mut self) {
        while let Some(route) = self.networks.pop() {
            // The adapter may already have been removed when the packet loop ended.
            let _ = self.change(&route, false);
        }
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(target_os = "linux")]
impl Installed {
    fn change(&self, route: &IpNet, add: bool) -> Result<()> {
        let _ = self.index;
        command(
            "ip",
            &[
                if matches!(route, IpNet::V4(_)) {
                    "-4"
                } else {
                    "-6"
                },
                "route",
                if add { "add" } else { "del" },
                &route.to_string(),
                "dev",
                &self.name,
            ],
        )
    }
}

#[cfg(target_os = "linux")]
fn configure_v6(name: &str) -> Result<()> {
    command(
        "ip",
        &[
            "-6",
            "address",
            "add",
            "fd83:6567::1/126",
            "dev",
            name,
            "nodad",
        ],
    )
}

fn command(program: &str, arguments: &[&str]) -> Result<()> {
    let output = std::process::Command::new(program)
        .args(arguments)
        .output()?;
    ensure!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(target_os = "windows")]
impl Installed {
    fn change(&self, route: &IpNet, add: bool) -> Result<()> {
        use windows_sys::Win32::{
            NetworkManagement::IpHelper::{
                CreateIpForwardEntry2, DeleteIpForwardEntry2, InitializeIpForwardEntry,
                MIB_IPFORWARD_ROW2,
            },
            NetworkManagement::Ndis::NET_LUID_LH,
            Networking::WinSock::{
                AF_INET, AF_INET6, MIB_IPPROTO_NETMGMT, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
            },
        };
        let _ = &self.name;
        let mut row: MIB_IPFORWARD_ROW2 = unsafe { std::mem::zeroed() };
        unsafe { InitializeIpForwardEntry(&mut row) };
        row.InterfaceIndex = self.index.try_into()?;
        row.InterfaceLuid = NET_LUID_LH { Value: 0 };
        row.Metric = 0;
        row.Protocol = MIB_IPPROTO_NETMGMT;
        row.DestinationPrefix.PrefixLength = route.prefix_len();
        row.DestinationPrefix.Prefix = match route {
            IpNet::V4(net) => {
                let mut address: SOCKADDR_IN = unsafe { std::mem::zeroed() };
                address.sin_family = AF_INET;
                address.sin_addr.S_un.S_addr = u32::from_ne_bytes(net.network().octets());
                row.NextHop.si_family = AF_INET;
                SOCKADDR_INET { Ipv4: address }
            }
            IpNet::V6(net) => {
                let mut address: SOCKADDR_IN6 = unsafe { std::mem::zeroed() };
                address.sin6_family = AF_INET6;
                address.sin6_addr.u.Byte = net.network().octets();
                row.NextHop.si_family = AF_INET6;
                SOCKADDR_INET { Ipv6: address }
            }
        };
        let status = if add {
            unsafe { CreateIpForwardEntry2(&row) }
        } else {
            unsafe { DeleteIpForwardEntry2(&row) }
        };
        if status != 0 {
            return Err(std::io::Error::from_raw_os_error(status as i32).into());
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn configure_v6(name: &str) -> Result<()> {
    command(
        "netsh.exe",
        &[
            "interface",
            "ipv6",
            "add",
            "address",
            &format!("interface={name}"),
            "address=fd83:6567::1/126",
            "store=active",
        ],
    )
}
