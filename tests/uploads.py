#!/usr/bin/env python3
"""Verify streaming, framing and cancellation through the real HTTP proxy."""
import argparse
import hashlib
import http.client
import http.server
import json
from pathlib import Path
import tempfile
import threading
import time
import uuid

BLOCK = bytes(range(256)) * 256
SIZE = 64 * 1024 * 1024


class Receiver(http.server.BaseHTTPRequestHandler):
    progress = {}

    def log_message(self, *args):
        pass

    def reply(self, result):
        data = json.dumps(result).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply(self.progress.get(self.path, "waiting"))

    def do_POST(self):
        digest = hashlib.sha256()
        total = 0
        length = self.headers.get("Content-Length")
        chunked = self.headers.get("Transfer-Encoding") == "chunked"
        assert chunked != (length is not None)
        remaining = int(length or 0)
        try:
            while remaining or chunked:
                if chunked:
                    remaining = int(self.rfile.readline(100).strip(), 16)
                    if not remaining:
                        break
                while remaining:
                    data = self.rfile.read(min(remaining, len(BLOCK)))
                    if not data:
                        raise EOFError
                    digest.update(data)
                    total += len(data)
                    remaining -= len(data)
                    self.progress[self.path] = "receiving"
                if chunked and self.rfile.read(2) != b"\r\n":
                    raise EOFError
        except (EOFError, OSError, ValueError):
            self.progress[self.path] = "aborted"
            return
        self.progress[self.path] = "complete"
        self.reply({"size": total, "digest": digest.hexdigest(), "chunked": chunked,
                    "type": self.headers["Content-Type"]})


def exercise(address):
    def wait_for(path, expected):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            check = http.client.HTTPConnection(address, timeout=5)
            check.request("GET", path)
            result = check.getresponse()
            state = result.read()
            check.close()
            if result.status == 200 and json.loads(state) == expected:
                return
            time.sleep(0.05)
        raise AssertionError((expected, state))

    for mode in ("multipart", "chunked", "abort"):
        path = "/upload/" + uuid.uuid4().hex
        client = http.client.HTTPConnection(address, timeout=60)
        client.putrequest("POST", path)
        digest = hashlib.sha256()
        chunked = mode == "chunked"
        prefix = b'--eg-boundary\r\nContent-Disposition: form-data; name="file"; filename="blob"\r\n\r\n'
        suffix = b"\r\n--eg-boundary--\r\n"
        if chunked:
            content_type = "application/octet-stream"
            prefix = suffix = b""
            client.putheader("Transfer-Encoding", "chunked")
        else:
            content_type = "multipart/form-data; boundary=eg-boundary"
            client.putheader("Content-Length", SIZE + len(prefix) + len(suffix))
        client.putheader("Content-Type", content_type)
        client.endheaders()

        def send(data):
            digest.update(data)
            if chunked:
                data = f"{len(data):x}\r\n".encode() + data + b"\r\n"
            client.send(data)

        try:
            send(prefix + BLOCK)
            # Keep the rest of the file withheld until the backend observes bytes.
            wait_for(path, "receiving")
            if mode == "abort":
                client.close()
                wait_for(path, "aborted")
                print("PASS client abort closes upstream", flush=True)
                continue
            for _ in range(SIZE // len(BLOCK) - 1):
                send(BLOCK)
            send(suffix)
            response = client.getresponse()
            result = json.loads(response.read())
            assert response.status == 200 and result == {
                "size": SIZE + len(prefix) + len(suffix), "digest": digest.hexdigest(),
                "chunked": chunked, "type": content_type,
            }, result
            print("PASS", mode, "64 MiB, early delivery and SHA-256", result, flush=True)
        finally:
            client.close()


def standalone():
    from e2e import gateway, free_port

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Receiver) as server, \
            tempfile.TemporaryDirectory(prefix="eg-uploads-") as folder:
        directory = Path(folder)
        config = directory / "snapshot.json"
        config.write_text(json.dumps({
            "targets": {"files": {"kind": "service", "url": f"http://127.0.0.1:{server.server_port}"}},
            "policies": {"bounded": {"max_input_bytes": 1024}},
            "routes": [
                {"name": "files", "prefix": "/upload", "target": "files", "require_token": False},
                {"name": "limited", "prefix": "/limited", "target": "files",
                 "require_token": False, "policies": ["bounded"]},
            ],
        }))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        port = free_port()
        try:
            with gateway(directory, config, free_port(), port):
                exercise(f"127.0.0.1:{port}")
                client = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                client.request("POST", "/limited", BLOCK)
                response = client.getresponse()
                response.read()
                client.close()
                assert response.status == 400 and "/limited" not in Receiver.progress
                print("PASS size policy rejects before forwarding", flush=True)
                client = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                client.putrequest("POST", "/limited")
                client.putheader("Content-Length", SIZE)
                client.endheaders()
                # Cross the inspection limit without racing a write after rejection.
                for _ in range(4 * 1024 * 1024 // len(BLOCK)):
                    client.send(BLOCK)
                client.send(b"x")
                response = client.getresponse()
                response.read()
                client.close()
                assert response.status == 413 and "/limited" not in Receiver.progress
                print("PASS inspection limit returns 413 before forwarding", flush=True)
        finally:
            server.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    options = parser.add_mutually_exclusive_group()
    options.add_argument("--serve", type=int)
    options.add_argument("--gateway", help="host:port routed to the receiver")
    args = parser.parse_args()
    if args.serve:
        http.server.ThreadingHTTPServer(("0.0.0.0", args.serve), Receiver).serve_forever()
    elif args.gateway:
        exercise(args.gateway)
    else:
        standalone()
