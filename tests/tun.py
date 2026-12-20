#!/usr/bin/env python3
"""Exercise an elevated eg-tun against tun_proxy_fixture.py on another host."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import time

DESTINATION = "203.0.113.87"
URL = f"http://{DESTINATION}:18087/through-tun"
WINDOWS = os.name == "nt"


def command(*args):
    return subprocess.run(args, capture_output=True, text=True, errors="replace", check=True).stdout


def selected_route():
    if WINDOWS:
        rows = command("route.exe", "print", DESTINATION).splitlines()
        return [row.strip() for row in rows if row.split()[:1] == [DESTINATION]]
    return command("ip", "-4", "route", "show", "exact", f"{DESTINATION}/32").splitlines()


def default_route():
    if WINDOWS:
        rows = command("route.exe", "print", "0.0.0.0").splitlines()
        return [row.split() for row in rows if row.split()[:2] == ["0.0.0.0", "0.0.0.0"]]
    return command("ip", "-4", "route", "show", "default").splitlines()


def probe():
    curl = "curl.exe" if WINDOWS else "curl"
    return subprocess.run(
        [curl, "-fsS", "--noproxy", "*", "--max-time", "8", URL],
        capture_output=True,
        text=True,
        timeout=12,
    )


def await_condition(predicate, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.2)
    raise AssertionError("condition did not become true")


def takeover(executable, proxy, wintun, kill):
    with tempfile.TemporaryDirectory(prefix="easegress-tun-") as tmp:
        ready, stop = Path(tmp) / "ready", Path(tmp) / "stop"
        args = [
            executable, "--proxy", proxy, "--route", f"{DESTINATION}/32",
            "--ready-file", ready, "--stop-file", stop,
        ]
        if wintun:
            args += ["--wintun", wintun]
        with open(Path(tmp) / "process.log", "w+", encoding="utf-8") as log:
            proc = subprocess.Popen(args, stdout=log, stderr=subprocess.STDOUT)
            try:
                await_condition(lambda: ready.exists() or proc.poll() is not None, 150)
                if not ready.exists():
                    log.seek(0)
                    raise AssertionError(log.read())
                assert selected_route(), "the adapter is ready without the destination route"
                response = probe()
                assert (response.returncode, response.stdout) == (0, "through-tun"), response
                if kill:
                    proc.kill()
                else:
                    stop.touch()
                result = proc.wait(timeout=60)
                assert kill or result == 0, result
                await_condition(lambda: not selected_route(), 30)
            finally:
                if proc.poll() is None:
                    stop.touch()
                    try:
                        proc.wait(timeout=60)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=20)
        print(f"{'forced termination' if kill else 'graceful stop'}: traffic and route restoration verified")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("executable", type=Path)
    parser.add_argument("--proxy", required=True)
    parser.add_argument("--wintun", type=Path)
    args = parser.parse_args()
    defaults = default_route()
    assert defaults, "a default route is required for this test"
    assert not selected_route(), "the fixture route already exists"
    assert probe().returncode != 0, "fixture is already reachable without a TUN"
    for kill in (False, True):
        takeover(args.executable.resolve(), args.proxy, args.wintun, kill)
        assert default_route() == defaults, "the default route changed"
        assert probe().returncode != 0, "fixture remains reachable after stopping the TUN"


if __name__ == "__main__":
    main()
