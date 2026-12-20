#!/usr/bin/env python3
"""Stage the target's built TUN helper and, on Windows, the signed driver."""
import argparse
import hashlib
import io
from pathlib import Path
import shutil
import urllib.request
import zipfile

WINTUN_URL = "https://www.wintun.net/builds/wintun-0.14.1.zip"
WINTUN_SHA256 = "07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("target")
    parser.add_argument("helper", type=Path)
    parser.add_argument("--wintun-archive", type=Path)
    args = parser.parse_args()
    windows = "-windows-" in args.target
    if not windows and "-linux-" not in args.target:
        parser.error("TUN packages use a Windows or Linux target")
    dest = Path(__file__).resolve().parent / "binaries"
    dest.mkdir(exist_ok=True)
    if windows:
        machine = {"x86_64": "amd64", "aarch64": "arm64"}.get(args.target.split("-")[0])
        if not machine:
            parser.error("unsupported Windows architecture")
        if args.wintun_archive:
            data = args.wintun_archive.read_bytes()
        else:
            with urllib.request.urlopen(WINTUN_URL, timeout=25) as response:
                data = response.read(2_000_000)
        if hashlib.sha256(data).hexdigest() != WINTUN_SHA256:
            raise ValueError("Wintun archive checksum mismatch")
        with zipfile.ZipFile(io.BytesIO(data)) as package:
            (dest / "wintun.dll").write_bytes(package.read(f"wintun/bin/{machine}/wintun.dll"))
            (dest / "WINTUN-LICENSE.txt").write_bytes(package.read("wintun/LICENSE.txt"))
    shutil.copy2(args.helper, dest / (f"eg-tun-{args.target}" + (".exe" if windows else "")))


if __name__ == "__main__":
    main()
