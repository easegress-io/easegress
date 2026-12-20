# Desktop system integration and HTTPS sharing

## System proxy

Open Connections and choose System integration.
Select the macOS network service when prompted and enter the exact domains or host-and-port pairs to route through Easegress.
The desktop app serves a loopback PAC file and accepts HTTP proxy traffic and HTTPS CONNECT for the selected destinations.
Other destinations follow a direct route in the PAC file.
Applications that use operating-system proxy settings participate automatically.
HTTPS CONNECT preserves end-to-end TLS and creates a connection record containing the destination and policy decision.

Easegress stores a backup of the prior PAC settings before applying changes.
Restore system settings from the same dialog to recover those values.
When external software has changed the settings in the meantime, report the conflict and use the operating system controls to resolve it.
The Linux integration targets GNOME-compatible GSettings.
Windows uses the current user's Internet Settings and broadcasts the change to WinINet.
macOS uses the selected network service's automatic proxy settings and inherits the current user's permission to change it.

## Transparent IP routing

On Windows and Linux, open Connections, then System integration, then Transparent TUN.
Enter the upstream proxy's numeric address and the destination CIDRs, select Start TUN, and approve the operating system's administrator prompt.
Select Restore routes to end the session and check the resulting status in the dialog.
The helper also stops when its desktop control connection closes.
The Windows installer puts the helper and its signed Wintun DLL in Program Files.
The Debian package installs the helper in `/usr/bin` and uses PolicyKit for elevation.
A running PolicyKit authentication agent is required when the Linux session asks for credentials.

For terminal use, run the `eg-tun` companion from an elevated Windows terminal or with `sudo` on Linux.
On Windows, place the architecture-matched official Wintun DLL next to the executable in a trusted directory, or pass its path with `--wintun`.
On Linux, install `iproute2` and make `/dev/net/tun` available.

```sh
eg-tun --proxy socks5://192.0.2.10:1080 --route 203.0.113.0/24
```

Set `EASEGRESS_TUN_PROXY` instead of passing the URL on the command line when supplying proxy credentials.
Use a reachable forward proxy with a numeric address.
The SOCKS5 endpoint must support UDP ASSOCIATE for UDP traffic, and an HTTP CONNECT endpoint supports TCP only.
Repeat `--route` for each IPv4 or IPv6 destination range.
The adapter owns only the routes it creates, excludes the proxy address, and leaves the operating system's DNS settings unchanged.
More-specific existing routes continue to take precedence.
Press Ctrl+C to remove the temporary adapter and its routes.
For process supervision, pass distinct paths for `--ready-file` and `--stop-file` under a directory writable only by the supervisor and the helper.

Before bundling a Windows or Linux installer, build `eg-tun` for the same target as the desktop app.
Run `python3 desktop/prepare-tun.py TARGET PATH_TO_HELPER` before bundling to stage the helper and, on Windows, the checksum-pinned Wintun distribution.

## Password-protected HTTPS sharing

Provide a DNS zone that points wildcard subdomains to the share listener and a valid certificate covering those subdomains.
Set `EASEGRESS_SHARE_CONFIG` to a YAML file in the process environment before starting Easegress.

```yaml
bind: 0.0.0.0:19443
domain: preview.example.org
public_port: 443
certificate: /path/to/fullchain.pem
private_key: /path/to/privkey.pem
```

Set `public_port` to the external port when traffic is forwarded to a different local port.
Open Connections, choose HTTPS shares, and enter the local service port and lifetime.
Easegress assigns each share a separate HTTPS origin and generates a random password for the `guest` account.
Copy the password when creating the share.
A share forwards GET and HEAD to the chosen loopback HTTP service.
Use a service with relative redirects for navigation.
The password and lifetime checks run on every request.
Revoking a share removes its authorization immediately.

## Recipe packages

Open Connections and choose Recipes.
Choose a JSON package and one or more routes.
Review the resulting Twin report and publish it to activate the Recipe.

```json
{
  "name": "preview-limit",
  "version": "1.0.0",
  "policy": {"requests_per_minute": 30}
}
```

For a Wasm Recipe provide `component.sha256` and `component.encoded` with the SHA-256 digest and standard Base64 bytes of the component.
Components use the WIT contract in `examples/plugin.wit`.
Easegress verifies the digest and compiles the component before publishing.
To upgrade, upload a package with the same name and a newer semantic version.
Use snapshot history to roll back the active component and settings.
