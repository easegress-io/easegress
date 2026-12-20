#!/usr/bin/env python3
"""Run the installed Linux package in an isolated GNOME settings session."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time

from e2e import Fixture, request

SCHEMA = "org.gnome.system.proxy"


def gsettings(key):
    return subprocess.check_output(["gsettings", "get", SCHEMA, key], text=True).strip()


def main():
    original = gsettings("mode"), gsettings("autoconfig-url")
    with tempfile.TemporaryDirectory(prefix="eg-linux-package-") as directory:
        state = Path(directory)
        fixture = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        log = (state / "app.log").open("w+")
        app = subprocess.Popen(["easegress-desktop"], env={**os.environ, "EASEGRESS_DATA_DIR": directory},
                               stdout=log, stderr=log)
        token = None
        admin = "http://127.0.0.1:19080"

        def api(path, body=None):
            return request(admin + "/api" + path, body, token)

        try:
            deadline = time.monotonic() + 50
            while time.monotonic() < deadline and app.poll() is None:
                try:
                    token = (state / "admin.token").read_text().strip()
                    if api("/status")[0] == 200:
                        break
                except OSError:
                    pass
                time.sleep(0.15)
            else:
                log.seek(0)
                raise AssertionError(log.read())
            assert request("http://127.0.0.1:19081/healthz")[0] == 200
            print("PASS installed Linux Tauri package and embedded runtime", flush=True)
            native_window = None
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                native_window = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True)
                if '"Easegress"' in native_window:
                    break
                time.sleep(.2)
            assert '"Easegress"' in native_window
            print("PASS native GTK/WebKit desktop window", flush=True)
            status, result, _ = api("/system-proxy", {"authorities": [f"127.0.0.1:{fixture.server_port}"]})
            assert status == 200, result
            assert gsettings("mode") == "'auto'" and "127.0.0.1:19082" in gsettings("autoconfig-url")
            url = f"http://127.0.0.1:{fixture.server_port}/through-system-proxy"
            command = ["curl", "-fsS", "--noproxy", "", "--proxy", "http://127.0.0.1:19082"]
            assert json.loads(subprocess.check_output(command + [url]))["path"] == "/through-system-proxy"
            assert json.loads(subprocess.check_output(command + ["--proxytunnel", url]))["path"] == "/through-system-proxy"
            rejected=subprocess.run(command + ["http://example.invalid/"], capture_output=True)
            assert rejected.returncode != 0 and b"403" in rejected.stderr
            print("PASS actual GNOME system PAC, HTTP, CONNECT and destination policy", flush=True)
            assert api("/system-proxy/restore", {})[0] == 200
            assert (gsettings("mode"), gsettings("autoconfig-url")) == original
            print("PASS exact Linux system settings restoration", flush=True)
        finally:
            if token:
                try:
                    api("/system-proxy/restore", {})
                except OSError:
                    pass
            app.terminate()
            app.wait(timeout=15)
            log.close()
            fixture.shutdown()
            fixture.server_close()


if __name__ == "__main__":
    main()
