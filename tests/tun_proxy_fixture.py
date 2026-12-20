#!/usr/bin/env python3
"""An isolated CONNECT peer. It serves one synthetic destination, never forwards traffic."""
import argparse
import socketserver


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        request = self.rfile.readline(4096)
        if not request.startswith(b"CONNECT 203.0.113.87:18087 "):
            self.wfile.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            return
        while self.rfile.readline(4096).strip():
            pass
        self.wfile.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        request = self.rfile.readline(4096)
        while self.rfile.readline(4096).strip():
            pass
        if request.startswith(b"GET /through-tun "):
            self.wfile.write(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nthrough-tun")
            print("fixture received a transparent connection", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    args = parser.parse_args()
    with socketserver.ThreadingTCPServer(("127.0.0.1", args.port), Handler) as server:
        server.serve_forever()
