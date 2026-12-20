#!/usr/bin/env python3
"""Exercise native control APIs, HTTPS shares, Recipe upgrades and OIDC sign-in."""
import base64
import hashlib
import http.cookiejar
import http.server
import json
import os
from pathlib import Path
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

from e2e import Fixture, free_port, gateway, request


def b64(data):
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


def openssl(*args, data=None):
    return subprocess.run(["openssl", *map(str, args)], input=data, check=True,
                          capture_output=True).stdout


def certificates(directory, label, san):
    key, cert = directory / f"{label}.key", directory / f"{label}.crt"
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", f"/CN={label}", "-addext", f"subjectAltName={san}",
            "-addext", "basicConstraints=critical,CA:FALSE", "-keyout", key, "-out", cert)
    return key, cert


def identity_provider(cert, key, callback):
    modulus = openssl("rsa", "-in", key, "-noout", "-modulus").decode().strip().split("=", 1)[1]
    jwk = {"kty": "RSA", "alg": "RS256", "use": "sig", "kid": "fixture",
           "n": b64(bytes.fromhex(modulus)), "e": "AQAB"}
    active_codes = {}
    subjects = ["operator-1", "viewer-1", "unauthorized", "invalid-nonce"]
    flow_validated = []

    class Identity(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def reply(self, value, status=200):
            body = json.dumps(value).encode()
            self.send_response(status)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            url = urllib.parse.urlsplit(self.path)
            issuer = f"https://127.0.0.1:{self.server.server_port}"
            if url.path == "/.well-known/openid-configuration":
                self.reply({"issuer": issuer, "authorization_endpoint": issuer + "/authorize",
                            "token_endpoint": issuer + "/token", "jwks_uri": issuer + "/keys",
                            "response_types_supported": ["code"], "subject_types_supported": ["public"],
                            "id_token_signing_alg_values_supported": ["RS256"],
                            "code_challenge_methods_supported": ["S256"]})
            elif url.path == "/keys":
                self.reply({"keys": [jwk]})
            elif url.path == "/authorize":
                args = urllib.parse.parse_qs(url.query)
                assert args["redirect_uri"] == [callback]
                assert args["client_id"] == ["easegress-test"]
                assert args["code_challenge_method"] == ["S256"]
                code = os.urandom(12).hex()
                active_codes[code] = (args, subjects.pop(0))
                self.send_response(303)
                self.send_header("location", callback + "?" + urllib.parse.urlencode(
                    {"code": code, "state": args["state"][0]}))
                self.end_headers()
            else:
                self.reply({}, 404)

        def do_POST(self):
            assert self.path == "/token"
            form = urllib.parse.parse_qs(self.rfile.read(int(self.headers["content-length"])).decode())
            args, subject = active_codes.pop(form["code"][0])
            assert form["redirect_uri"] == [callback]
            assert b64(hashlib.sha256(form["code_verifier"][0].encode()).digest()) == args["code_challenge"][0]
            flow_validated.append(subject)
            now = int(time.time())
            header = b64(b'{"typ":"JWT","alg":"RS256","kid":"fixture"}')
            claims = b64(json.dumps({"iss": f"https://127.0.0.1:{self.server.server_port}",
                                    "sub": "operator-1" if subject == "invalid-nonce" else subject,
                                    "aud": "easegress-test", "iat": now, "exp": now+300,
                                    "nonce": "unrelated" if subject == "invalid-nonce" else args["nonce"][0]}).encode())
            token = f"{header}.{claims}"
            signature = openssl("dgst", "-sha256", "-sign", key, data=token.encode())
            self.reply({"id_token": token + "." + b64(signature), "access_token": "fixture", "token_type": "Bearer"})

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Identity)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, flow_validated


def main():
    admin_port, proxy_port, share_port = (free_port() for _ in range(3))
    admin = f"http://127.0.0.1:{admin_port}"
    upstream = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix="eg-product-") as tmp:
        directory = Path(tmp)
        share_key, share_cert = certificates(directory, "shares.example.test", "DNS:*.shares.example.test")
        oidc_key, oidc_cert = certificates(directory, "local-idp", "IP:127.0.0.1")
        share_settings = directory / "share.json"
        share_settings.write_text(json.dumps({"bind": f"127.0.0.1:{share_port}", "domain": "shares.example.test",
                                             "certificate": str(share_cert), "private_key": str(share_key)}))
        callback = admin + "/auth/callback"
        idp, verified = identity_provider(oidc_cert, oidc_key, callback)
        oidc_settings = directory / "oidc.json"
        oidc_settings.write_text(json.dumps({"issuer": f"https://127.0.0.1:{idp.server_port}",
                                           "client_id": "easegress-test", "callback": callback,
                                           "operators": ["operator-1"], "viewers": ["viewer-1"],
                                           "ca_file": str(oidc_cert)}))
        source = directory / "snapshot.json"
        source.write_text(json.dumps({"targets": {"app": {"kind": "service", "url": f"http://127.0.0.1:{upstream.server_port}"}},
                                      "routes": [{"name": "app", "prefix": "/", "target": "app", "require_token": False}]}))
        try:
            with gateway(directory, source, admin_port, proxy_port, environment={
                "EASEGRESS_SHARE_CONFIG": str(share_settings), "EASEGRESS_SSO_CONFIG": str(oidc_settings)
            }):
                admin_token = (directory / "state/admin.token").read_text().strip()

                def api(path, body=None):
                    return request(admin + "/api" + path, body, admin_token)

                def share_fetch(share, password=None):
                    url = urllib.parse.urlsplit(share["url"])
                    header = [] if password is None else ["-u", "guest:" + password]
                    response = subprocess.check_output(["curl", "-sS", "--noproxy", "*", "--cacert", str(share_cert),
                                                        "--resolve", f"{url.hostname}:{url.port}:127.0.0.1", "-w", "%{http_code}",
                                                        *header, share["url"] + "page?example=yes"], text=True)
                    return int(response[-3:]), response[:-3]

                while not api("/shares")[1]["available"]:
                    time.sleep(0.1)
                share = api("/shares", {"name": "preview", "local_port": upstream.server_port, "ttl_seconds": 3})[1]
                assert share_fetch(share)[0] == 401
                assert share_fetch(share, "incorrect")[0] == 401
                status, page = share_fetch(share, share["password"])
                assert status == 200 and json.loads(page)["path"] == "/page?example=yes"
                assert "password" not in api("/shares")[1]["shares"][0]
                time.sleep(3)
                assert share_fetch(share, share["password"])[0] == 404
                share = api("/shares", {"name": "revoked preview", "local_port": upstream.server_port, "ttl_seconds": 60})[1]
                assert api("/shares/" + share["id"] + "/revoke", {})[0] == 200
                assert share_fetch(share, share["password"])[0] == 404
                print("PASS HTTPS isolation, password, expiry and immediate revocation", flush=True)

                component = (Path(__file__).resolve().parents[1] / "examples/identity.component.wat").read_bytes()
                policy = {
                    "name": "preview", "version": "1.0.0", "policy": {"allow": "true"},
                    "component": {"sha256": hashlib.sha256(component).hexdigest(),
                                  "encoded": base64.b64encode(component).decode()}
                }
                corrupt = {**policy, "component": {**policy["component"], "sha256": "0" * 64}}
                assert api("/recipes/stage", {"recipe": corrupt, "routes": ["app"]})[0] == 400
                installed = api("/recipes/stage", {"recipe": policy, "routes": ["app"]})[1]
                assert installed["passed"] and api("/promote", {"report_id": installed["id"]})[0] == 200
                assert api("/recipes")[1][0]["recipe"]["version"] == "1.0.0"
                code, value, _ = request(f"http://127.0.0.1:{proxy_port}/", {"example":"recipe"}, method="POST")
                assert code == 200 and value["received"]["example"] == "recipe"

                assert api("/recipes/stage", {"recipe": policy, "routes": ["app"]})[0] == 400
                upgraded = api("/recipes/stage", {"recipe": {**policy, "version": "2.0.0"}, "routes": ["app"]})[1]
                assert upgraded["passed"] and api("/promote", {"report_id": upgraded["id"]})[0] == 200
                assert api("/recipes")[1][0]["recipe"]["version"] == "2.0.0"
                assert api(f"/snapshots/{installed['candidate_revision']}/rollback",
                           {"expected_revision": upgraded["candidate_revision"]})[0] == 200
                assert api("/recipes")[1][0]["recipe"]["version"] == "1.0.0"
                print("PASS versioned Recipe staged, activated, upgraded and rolled back", flush=True)

                def sign_in():
                    cookies = http.cookiejar.CookieJar()
                    context = ssl.create_default_context(cafile=oidc_cert)
                    browser = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cookies),
                                                          urllib.request.HTTPSHandler(context=context))
                    with browser.open(admin + "/auth/start", timeout=10) as response:
                        assert response.geturl() == admin + "/"
                    return browser

                operator, viewer = sign_in(), sign_in()
                for browser, role in ((operator, True), (viewer, False)):
                    session = json.load(browser.open(admin + "/auth/status"))["session"]
                    assert session["operator"] is role
                    assert browser.open(admin + "/api/status").status == 200
                    update = urllib.request.Request(admin + "/api/settings/recording", b'{"enabled":true}',
                                                   {"Content-Type": "application/json", "Origin": admin})
                    try:
                        assert browser.open(update).status == 200 and role
                    except urllib.error.HTTPError as error:
                        assert not role and error.code == 403
                try:
                    sign_in()
                    raise AssertionError("unassigned subject signed in")
                except urllib.error.HTTPError as error:
                    assert error.code == 403
                try:
                    sign_in()
                    raise AssertionError("provider token with mismatched nonce was accepted")
                except urllib.error.HTTPError as error:
                    assert error.code == 401
                assert verified == ["operator-1", "viewer-1", "unauthorized", "invalid-nonce"]
                print("PASS signed OIDC claims, PKCE, operator/viewer authorization and denied company identity", flush=True)
        finally:
            idp.shutdown()
            idp.server_close()
            upstream.shutdown()
            upstream.server_close()


if __name__ == "__main__":
    main()
