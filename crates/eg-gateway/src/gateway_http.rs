// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::*;
use axum::http::{HeaderName, HeaderValue, Uri};
use eg_core::{GatewayPath, HeaderEdits};

#[derive(Clone, Copy)]
pub struct ListenerContext {
    pub port: u16,
    pub secure: bool,
}

pub fn authority<'a>(uri: &'a Uri, headers: &'a HeaderMap) -> Option<&'a str> {
    uri.authority().map(|value| value.as_str()).or_else(|| {
        let value = headers.get("host")?.to_str().ok()?;
        value.parse::<axum::http::uri::Authority>().ok()?;
        Some(value)
    })
}

pub fn find_route<'a>(active: &'a Active, request: &Request) -> Option<&'a Route> {
    let port = request
        .extensions()
        .get::<ListenerContext>()
        .map(|context| context.port);
    let hostname = request_host(request.uri(), request.headers());
    let query: Vec<_> =
        url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes()).collect();
    let grpc = request
        .headers()
        .get("content-type")
        .is_some_and(|value| value.as_bytes().starts_with(b"application/grpc"));
    active.snapshot.route_for_request(
        request.method().as_str(),
        request.uri().path(),
        &hostname,
        port,
        |rule| {
            (!rule.grpc || grpc)
                && rule.headers.iter().all(|(name, expected)| {
                    request
                        .headers()
                        .get_all(name)
                        .iter()
                        .any(|value| value.as_bytes() == expected.as_bytes())
                })
                && rule.query.iter().all(|(name, expected)| {
                    query
                        .iter()
                        .any(|(key, value)| key == name && value == expected)
                })
        },
    )
}

pub fn edits(headers: &mut HeaderMap, edits: &HeaderEdits) -> Result<()> {
    for name in &edits.remove {
        headers.remove(name);
    }
    for (name, value) in &edits.set {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(value)?,
        );
    }
    for (name, value) in &edits.add {
        headers.append(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(value)?,
        );
    }
    Ok(())
}

pub fn path(change: &GatewayPath, original: &str, matched: &str) -> String {
    match change {
        GatewayPath::Full { value } => value.clone(),
        GatewayPath::Prefix { value } => {
            let suffix = original
                .strip_prefix(matched.trim_end_matches('/'))
                .unwrap_or_default();
            let out = format!("{}{}", value.trim_end_matches('/'), suffix);
            if out.is_empty() { "/".into() } else { out }
        }
    }
}

pub fn redirect(
    rule: &eg_core::GatewayRedirect,
    request: &Request,
    matched: &str,
) -> Result<Response> {
    let context = request.extensions().get::<ListenerContext>();
    let scheme = rule.scheme.as_deref().unwrap_or_else(|| {
        if context.is_some_and(|scope| scope.secure) {
            "https"
        } else {
            "http"
        }
    });
    let host = rule
        .hostname
        .clone()
        .unwrap_or_else(|| request_host(request.uri(), request.headers()));
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = rule
        .port
        .or_else(|| {
            if rule.scheme.is_some() {
                Some(default_port)
            } else {
                context.map(|scope| scope.port)
            }
        })
        .unwrap_or(default_port);
    let original = request.uri();
    let path = rule
        .path
        .as_ref()
        .map(|value| path(value, original.path(), matched))
        .unwrap_or_else(|| original.path().into());
    let suffix = original
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let authority = if port == default_port {
        host
    } else {
        format!("{host}:{port}")
    };
    let location = format!("{scheme}://{authority}{path}{suffix}");
    let location: Uri = location.parse()?;
    Ok((
        StatusCode::from_u16(rule.status_code.unwrap_or(302))?,
        [("location", location.to_string())],
    )
        .into_response())
}

pub fn cors(rule: &eg_core::GatewayCors, request: &Request) -> (Option<StatusCode>, HeaderMap) {
    let mut headers = HeaderMap::new();
    let incoming = request.headers();
    let preflight = request.method() == axum::http::Method::OPTIONS
        && incoming.contains_key("access-control-request-method")
        && incoming.contains_key("origin");
    let Some(origin) = incoming.get("origin").and_then(|value| value.to_str().ok()) else {
        return (None, headers);
    };
    headers.append("vary", HeaderValue::from_static("Origin"));
    let wildcard = rule.origins.iter().any(|value| value == "*");
    let valid = url::Url::parse(origin).is_ok_and(|origin| {
        matches!(origin.scheme(), "http" | "https")
            && origin.host().is_some()
            && origin.username().is_empty()
            && origin.password().is_none()
            && origin.path() == "/"
            && origin.query().is_none()
            && origin.fragment().is_none()
    });
    let allowed = valid
        && (wildcard
            || rule.origins.iter().any(|pattern| {
                pattern == origin
                    || pattern.split_once('*').is_some_and(|(scheme, suffix)| {
                        origin
                            .strip_prefix(scheme)
                            .and_then(|value| value.strip_suffix(suffix))
                            .is_some_and(|label| !label.is_empty() && !suffix.is_empty())
                    })
            }));
    if !allowed {
        return (preflight.then_some(StatusCode::FORBIDDEN), headers);
    }
    let mut methods = rule.methods.join(", ");
    let mut allowed_headers = rule.headers.join(", ");
    if preflight {
        headers.append(
            "vary",
            HeaderValue::from_static(
                "Access-Control-Request-Method, Access-Control-Request-Headers",
            ),
        );
        let method = incoming
            .get("access-control-request-method")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let names = incoming
            .get("access-control-request-headers")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let all_methods = rule.methods.iter().any(|value| value == "*");
        let all_headers = rule.headers.iter().any(|value| value == "*");
        if (!all_methods && !rule.methods.iter().any(|value| value == method))
            || (!all_headers
                && names
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .any(|name| {
                        !rule
                            .headers
                            .iter()
                            .any(|value| value.eq_ignore_ascii_case(name))
                    }))
        {
            return (Some(StatusCode::FORBIDDEN), headers);
        }
        if rule.credentials {
            if all_methods {
                methods = method.into();
            }
            if all_headers {
                allowed_headers = names.into();
            }
        }
    }
    let mut add = |name: &'static str, value: &str| {
        if !value.is_empty()
            && let Ok(value) = HeaderValue::from_str(value)
        {
            headers.insert(name, value);
        }
    };
    add(
        "access-control-allow-origin",
        if wildcard && !rule.credentials {
            "*"
        } else {
            origin
        },
    );
    if rule.credentials {
        add("access-control-allow-credentials", "true");
    }
    add("access-control-expose-headers", &rule.expose.join(", "));
    if preflight {
        add("access-control-allow-methods", &methods);
        add("access-control-allow-headers", &allowed_headers);
        if let Some(age) = rule.max_age {
            add("access-control-max-age", &age.to_string());
        }
    }
    (preflight.then_some(StatusCode::NO_CONTENT), headers)
}

pub async fn send(
    request: reqwest::RequestBuilder,
    retry: Option<&eg_core::GatewayRetry>,
) -> std::result::Result<reqwest::Response, reqwest::Error> {
    let Some(retry) = retry else {
        return request.send().await;
    };
    for _ in 0..retry.attempts {
        let Some(attempt) = request.try_clone() else {
            break;
        };
        let result = attempt.send().await;
        let again = match &result {
            Ok(response) => retry.codes.contains(&response.status().as_u16()),
            Err(error) => error.is_connect() || error.is_timeout() || error.is_request(),
        };
        if !again {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(retry.backoff_ms)).await;
    }
    request.send().await
}

pub fn mirrors(
    runtime: &Runtime,
    active: &Active,
    rule: &eg_core::GatewayRule,
    request: &axum::http::request::Parts,
    body: &axum::body::Bytes,
) {
    for mirror in &rule.mirrors {
        if mirror.denominator == 0
            || Uuid::new_v4().as_u128() % u128::from(mirror.denominator)
                >= u128::from(mirror.numerator)
        {
            continue;
        }
        let backend = &mirror.backend;
        let target = backend.target.as_ref().or_else(|| {
            let count = backend.endpoints.len();
            (count > 0)
                .then(|| &backend.endpoints[(Uuid::new_v4().as_u128() % count as u128) as usize])
        });
        let Some((key, target)) = target.and_then(|key| active.snapshot.targets.get_key_value(key))
        else {
            continue;
        };
        let Ok(permit) = runtime.gateway_mirrors.clone().try_acquire_owned() else {
            break;
        };
        let url = format!(
            "{}{}",
            target.url.trim_end_matches('/'),
            request
                .uri
                .path_and_query()
                .map_or("/", |value| value.as_str())
        );
        let client = if let Some(client) = active.upstream_clients.get(key) {
            client
        } else if target.http2_prior_knowledge {
            &runtime.h2c_client
        } else {
            &runtime.client
        };
        let mut outbound = client
            .request(request.method.clone(), url)
            .timeout(Duration::from_millis(target.timeout_ms))
            .body(body.clone());
        for (name, value) in &request.headers {
            if !crate::proxy::sensitive_or_hop(name.as_str()) {
                outbound = outbound.header(name, value);
            }
        }
        tokio::spawn(async move {
            let _permit = permit;
            let _ = outbound.send().await;
        });
    }
}

pub(crate) async fn listener_authorize(
    runtime: &Runtime,
    active: &Active,
    request: &mut Request,
) -> ApiResult<()> {
    use eg_core::ListenerRequestFilter;
    let Some(context) = request.extensions().get::<ListenerContext>() else {
        return Ok(());
    };
    let hostname = request_host(request.uri(), request.headers());
    let Some(listener) = active.snapshot.gateway_listener(
        Some(context.port),
        &hostname,
        eg_core::GatewayTransport::Http,
    ) else {
        return Ok(());
    };
    for filter in &listener.request_filters {
        let ListenerRequestFilter::HttpAuthorization {
            target,
            path_prefix,
            allowed_headers,
            allowed_response_headers,
            body_limit,
        } = filter
        else {
            return Err(ApiError(
                StatusCode::BAD_GATEWAY,
                "invalid listener authorization configuration".into(),
            ));
        };
        let Some(backend) = active.snapshot.targets.get(target) else {
            return Err(ApiError(
                StatusCode::BAD_GATEWAY,
                "listener authorization backend unavailable".into(),
            ));
        };
        let payload = if *body_limit == 0 {
            axum::body::Bytes::new()
        } else {
            let bytes = axum::body::to_bytes(std::mem::take(request.body_mut()), *body_limit)
                .await
                .map_err(|_| {
                    ApiError(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "request exceeds authorization body limit".into(),
                    )
                })?;
            *request.body_mut() = axum::body::Body::from(bytes.clone());
            bytes
        };
        let client = active
            .upstream_clients
            .get(target)
            .unwrap_or(&runtime.client);
        let url = format!(
            "{}{}{}",
            backend.url.trim_end_matches('/'),
            path_prefix.trim_end_matches('/'),
            request
                .uri()
                .path_and_query()
                .map_or("/", |path| path.as_str())
        );
        let mut authorize = client
            .request(request.method().clone(), url)
            .timeout(Duration::from_millis(backend.timeout_ms))
            .header("content-length", payload.len())
            .body(payload);
        if let Some(host) = authority(request.uri(), request.headers()) {
            authorize = authorize.header("host", host);
        }
        for (name, value) in request.headers() {
            if name == "authorization"
                || (allowed_headers
                    .iter()
                    .any(|header| header.eq_ignore_ascii_case(name.as_str()))
                    && !crate::proxy::sensitive_or_hop(name.as_str()))
            {
                authorize = authorize.header(name, value);
            }
        }
        let response = authorize.send().await.map_err(|_| {
            ApiError(
                StatusCode::BAD_GATEWAY,
                "listener authorization service unavailable".into(),
            )
        })?;
        if response.status() != StatusCode::OK {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "listener authorization denied".into(),
            ));
        }
        for (name, value) in response.headers() {
            if (allowed_response_headers.is_empty()
                || allowed_response_headers
                    .iter()
                    .any(|header| header.eq_ignore_ascii_case(name.as_str())))
                && !crate::proxy::sensitive_or_hop(name.as_str())
                && name.as_str() != ":authority"
            {
                request.headers_mut().insert(name.clone(), value.clone());
            }
        }
    }
    Ok(())
}
