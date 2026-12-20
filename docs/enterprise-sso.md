# Company sign-in with OpenID Connect

Create an OpenID Connect authorization-code client in the company's identity provider.
Register the exact public control-tower callback URL ending in `/auth/callback`.
Expose the control tower through a TLS reverse proxy that can reach the loopback admin listener.
Preserve the external origin through that proxy so browser writes can be checked against the configured callback origin.

Start the Easegress process with `EASEGRESS_SSO_CONFIG` pointing to the following settings.

```yaml
issuer: https://identity.example.org/realms/company
client_id: easegress
client_secret: env:EASEGRESS_OIDC_SECRET
callback: https://control.example.org/auth/callback
operators:
  - OIDC_SUBJECT_FOR_THE_OPERATOR
viewers:
  - OIDC_SUBJECT_FOR_THE_VIEWER
```

Role entries use the issuer's immutable `sub` claim.
Operators can modify the gateway.
Viewers can read the dashboard and its records.
Use `ca_file` when the issuer presents a certificate issued by a private trust authority.
Easegress validates the issuer, signature, audience and nonce and requires a transaction-scoped PKCE verifier.
Sessions are held by the admin process and expire no later than the provider's ID token or one hour.
Keep browser requests on the same admin replica when routing several replica admin endpoints behind a proxy.
The local CLI admin token continues to authorize automation.

Run `python3 tests/product_features.py` for a loopback authorization-code exercise using a signed TLS OIDC fixture.
The test checks nonce validation through the library, PKCE, allowed roles and denial of a subject without a role.
