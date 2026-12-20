use crate::*;
use axum::{
    body::{Bytes, HttpBody, to_bytes},
    extract::{
        FromRequestParts,
        ws::{Message, WebSocketUpgrade},
    },
    http::HeaderValue,
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use std::time::Instant;

const MAX_BODY: usize = 4 * 1024 * 1024;

pub async fn handle(State(runtime): State<Arc<Runtime>>, mut request: Request) -> Response {
    let active = runtime.active.load_full();
    if crate::gateway_https::misdirected(&active, &request) {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    if let Err(error) =
        crate::gateway_http::listener_authorize(&runtime, &active, &mut request).await
    {
        return error.into_response();
    }
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    if request.method() == axum::http::Method::POST
        && let Some(name) = path.strip_prefix("/tools/")
        && active.snapshot.tool_recipes.contains_key(name)
    {
        return saved_tools::http(&runtime, &active, name, request)
            .await
            .unwrap_or_else(IntoResponse::into_response);
    }
    let Some(mut route) = crate::gateway_http::find_route(&active, &request).cloned() else {
        if request.method() == axum::http::Method::HEAD {
            return StatusCode::NOT_FOUND.into_response();
        }
        return ApiError(StatusCode::NOT_FOUND, "no route matched".into()).into_response();
    };
    let required = route.require_token;
    let task = match authenticate(&runtime, request.headers(), required) {
        Ok(task) => task,
        Err(error) => return authentication_error(error).into_response(),
    };
    if let Some(redirect) = route
        .gateway
        .as_ref()
        .and_then(|rule| rule.redirect.as_ref())
    {
        if let Some(task) = &task
            && let Err(error) = ensure_scope(task, &route.name)
        {
            return ApiError::from(error).into_response();
        }
        return crate::gateway_http::redirect(redirect, &request, &route.prefix)
            .unwrap_or_else(|error| ApiError::from(error).into_response());
    }
    let cors = route
        .gateway
        .as_ref()
        .and_then(|rule| rule.cors.as_ref())
        .map(|rule| crate::gateway_http::cors(rule, &request));
    if let Some((Some(status), headers)) = &cors {
        return (*status, headers.clone()).into_response();
    }
    let (active, canary_id) = match canary::select(&runtime, active, &mut route, task.as_ref()) {
        Ok(selected) => selected,
        Err(error) => {
            tracing::warn!(%error, "canary state unavailable");
            return ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "canary state unavailable".into(),
            )
            .into_response();
        }
    };
    let mut record = flight(&active, task.as_ref(), &method, &path);
    record.canary_id = canary_id;
    let id = record.id.clone();
    let start = Instant::now();
    let operation = execute(runtime.clone(), active, &route, task, request, &mut record);
    let result = if let Some(ms) = route.gateway.as_ref().and_then(|rule| rule.timeout_ms) {
        tokio::time::timeout(Duration::from_millis(ms), operation)
            .await
            .unwrap_or_else(|_| {
                Err(ApiError(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Gateway request timed out".into(),
                ))
            })
    } else {
        operation.await
    };
    let mut response = match result {
        Ok(response) => response,
        Err(error) => {
            record.status = error.0.as_u16();
            record.error = Some(error.1.clone());
            record.latency_ms = start.elapsed().as_millis() as u64;
            record.decisions.push(Decision {
                stage: "request".into(),
                verdict: "rejected".into(),
                reason: error.1.clone(),
            });
            runtime.record(&record);
            error.into_response()
        }
    };
    if let Some(rule) = &route.gateway
        && let Err(error) =
            crate::gateway_http::edits(response.headers_mut(), &rule.response_headers)
    {
        return ApiError::from(error).into_response();
    }
    if let Some((_, headers)) = cors {
        for name in [
            "access-control-allow-origin",
            "access-control-allow-credentials",
            "access-control-expose-headers",
            "access-control-allow-methods",
            "access-control-allow-headers",
            "access-control-max-age",
        ] {
            response.headers_mut().remove(name);
        }
        for (name, value) in &headers {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }
    response
        .headers_mut()
        .insert("x-easegress-trace", HeaderValue::from_str(&id).unwrap());
    response
}

// A body can only be consumed once. Keep the buffered path when routing,
// inspection, accounting or a second upstream attempt needs the bytes.
fn can_stream_upload(snapshot: &Snapshot, route: &Route) -> bool {
    if route.flow.is_some() || !route.policies.is_empty() {
        return false;
    }
    let service = |name: &String| {
        let target = &snapshot.targets[name];
        target.kind == eg_core::TargetKind::Service
            && target.policies.is_empty()
            && target.input_microusd_per_token == 0
            && target.input_nanousd_per_token == 0
    };
    if let Some(rule) = &route.gateway {
        if rule.retry.is_some() || !rule.mirrors.is_empty() {
            return false;
        }
        if !rule.backends.is_empty() {
            return rule
                .backends
                .iter()
                .all(|backend| backend.target.iter().chain(&backend.endpoints).all(service));
        }
    }
    route.target.as_ref().is_some_and(service)
}

async fn execute(
    runtime: Arc<Runtime>,
    active: Arc<Active>,
    route: &Route,
    task: Option<Task>,
    request: Request,
    record: &mut FlightRecord,
) -> ApiResult<Response> {
    if request
        .headers()
        .get("content-type")
        .is_some_and(|value| value.as_bytes().starts_with(b"application/grpc"))
    {
        return crate::transport::grpc(runtime, active, task, request, record).await;
    }
    let (mut parts, body) = request.into_parts();
    let json_content = parts
        .headers
        .get("content-type")
        .is_some_and(|value| value.as_bytes().starts_with(b"application/json"));
    let (mut upload, bytes) = if body.is_end_stream()
        || parts.headers.contains_key("upgrade")
        || (json_content && runtime.capture_bodies())
        || !can_stream_upload(&active.snapshot, route)
    {
        let bytes = to_bytes(body, MAX_BODY).await.map_err(|_| {
            ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request exceeds 4 MiB".into(),
            )
        })?;
        (None, bytes)
    } else {
        (Some(body), Bytes::new())
    };
    let is_json = json_content && !bytes.is_empty();
    let json_body = if is_json {
        serde_json::from_slice(&bytes)
            .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid JSON request".into()))?
    } else {
        Value::Null
    };
    let identity = task
        .as_ref()
        .map(|task| task.spec.identity.as_str())
        .unwrap_or("anonymous");
    let hostname = request_host(&parts.uri, &parts.headers);
    let plan = plan_selected(
        &active,
        route,
        parts.method.as_str(),
        parts.uri.path(),
        identity,
        &json_body,
    )
    .map_err(|error| {
        ApiError(
            if route.gateway.is_some() {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::FORBIDDEN
            },
            error.to_string(),
        )
    })?;
    if let Some(rule) = &route.gateway {
        crate::gateway_http::edits(&mut parts.headers, &rule.request_headers)?;
    }
    if let Some(task) = &task {
        ensure_scope(task, &plan.route.name)?;
    }
    record.route = Some(plan.route.name.clone());
    record.decisions = plan.decisions.clone();
    if let Some(id) = &record.canary_id {
        record.decisions.push(Decision {
            stage: "twin".into(),
            verdict: "canary".into(),
            reason: id.clone(),
        });
    }
    if parts
        .headers
        .get("upgrade")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
    {
        let target = &active.snapshot.targets[&plan.targets[0]];
        ensure!(
            target.kind == eg_core::TargetKind::Service,
            "WebSocket requires a service target"
        );
        enforce_attempt(&runtime,&active,&plan.policies,&mut Default::default(),identity,&plan.route.name,&json!({"identity":identity,"method":parts.method.as_str(),"path":parts.uri.path(),"body":json_body})).await?;
        let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &())
            .await
            .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error.to_string()))?;
        return websocket(
            runtime,
            active.clone(),
            task,
            upgrade,
            target.clone(),
            WebSocketRoute {
                plan: &plan,
                request: &parts,
            },
            record.clone(),
        )
        .await;
    }
    if let Some(rule) = &route.gateway {
        crate::gateway_http::mirrors(&runtime, &active, rule, &parts, &bytes);
    }
    let mut last_error = "all targets unavailable".to_string();
    let mut timed_out = false;
    let mut attempts = plan
        .targets
        .iter()
        .cloned()
        .zip(plan.attempt_policies.iter().cloned())
        .collect::<std::collections::VecDeque<_>>();
    let mut evaluated_rates = std::collections::BTreeSet::new();
    let mut budget_fallbacks = std::collections::BTreeSet::new();
    let mut request_reserved = false;
    let context = json!({"identity":identity,"method":parts.method.as_str(),"path":parts.uri.path(),"body":json_body});
    while let Some((name, policies)) = attempts.pop_front() {
        let target = &active.snapshot.targets[&name];
        let host = url::Url::parse(&target.url).map_err(anyhow::Error::from)?;
        active.compiled.permits(
            &active.snapshot,
            &policies,
            &context,
            host.host_str().unwrap_or_default(),
            None,
            bytes.len(),
        )?;
        enforce_attempt(
            &runtime,
            &active,
            &policies,
            &mut evaluated_rates,
            identity,
            &plan.route.name,
            &context,
        )
        .await?;
        record.target = Some(name.clone());
        let mut request_value = if is_json {
            active.compiled.transform(&policies, json_body.clone())?
        } else {
            Value::Null
        };
        let privacy = active.compiled.mask(
            &policies,
            &mut request_value,
            &Uuid::new_v4().simple().to_string(),
        )?;
        if runtime.capture_bodies() && is_json {
            record.replay = Some(
                json!({"method":parts.method.as_str(),"path":parts.uri.path(),"body":request_value,"identity":identity,"host":hostname}),
            );
        }
        let mut body = if is_json {
            Bytes::from(serde_json::to_vec(&request_value)?)
        } else {
            bytes.clone()
        };
        let mut adapted_path = None;
        let mut token_ceiling = 0;
        let max_tokens = policies
            .iter()
            .filter_map(|name| active.snapshot.policies[name].max_output_tokens)
            .min()
            .unwrap_or(4096);
        if target.kind == eg_core::TargetKind::Model {
            ensure_model_shape(target, &request_value)?;
            if let Some(model) = &target.model {
                request_value["model"] = json!(model);
            }
            let requested = request_value
                .get("max_tokens")
                .or_else(|| request_value.get("max_completion_tokens"))
                .or_else(|| request_value.get("max_output_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(max_tokens)
                .min(max_tokens);
            token_ceiling = requested;
            if parts.uri.path().ends_with("/responses") {
                request_value["max_output_tokens"] = json!(requested);
            } else if request_value.get("max_completion_tokens").is_some() {
                request_value["max_completion_tokens"] = json!(requested);
            } else {
                request_value["max_tokens"] = json!(requested);
            }
            if request_value.get("stream").and_then(Value::as_bool) == Some(true)
                && target.protocol == eg_core::ModelProtocol::Openai
                && !parts.uri.path().ends_with("/responses")
            {
                request_value["stream_options"] = json!({"include_usage":true});
            }
            let (path, adapted) =
                crate::adapter::request(parts.uri.path(), request_value, &target.protocol)?;
            request_value = adapted;
            if target.protocol == eg_core::ModelProtocol::Anthropic
                && request_value.get("max_tokens").is_none()
            {
                request_value["max_tokens"] = json!(requested);
            }
            adapted_path = Some(path);
            body = Bytes::from(serde_json::to_vec(&request_value).map_err(anyhow::Error::from)?);
        }
        let cache_policy = if target.kind == eg_core::TargetKind::Model
            && json_body.get("stream").and_then(Value::as_bool) != Some(true)
            && json_body.get("tools").is_none()
            && privacy.is_empty()
        {
            crate::cache::policy(&active, &policies)
        } else {
            None
        };
        let cache_maximum = cache_policy
            .as_ref()
            .map(|cache| crate::cache::reserve(&active, cache, body.len()))
            .unwrap_or(0);
        let maximum = target
            .cost(body.len() as u64, token_ceiling)
            .saturating_add(cache_maximum);
        let mut wallets = WalletReservations::new(runtime.storage.clone());
        let mut rejected = false;
        for policy_name in &policies {
            let Some(budget) = &active.snapshot.policies[policy_name].budget else {
                continue;
            };
            let key = budget.wallet(
                policy_name,
                identity,
                task.as_ref().map(|task| task.id.as_str()),
            )?;
            let is_fallback = budget.fallback_target.as_deref() == Some(name.as_str());
            let allowance = if is_fallback {
                budget.limit_microusd
            } else {
                budget.allowance()
            };
            match runtime
                .storage
                .reserve_wallet(&key, budget.limit_microusd, allowance, maximum)
            {
                Ok(id) => wallets.ids.push(id),
                Err(error) if eg_storage::budget_exceeded(&error) => {
                    let Some(fallback) = budget.fallback_target.as_ref().filter(|fallback| {
                        **fallback != name && budget_fallbacks.insert(policy_name.clone())
                    }) else {
                        return Err(ApiError(
                            StatusCode::PAYMENT_REQUIRED,
                            "policy budget exhausted".into(),
                        ));
                    };
                    let mut fallback_policies = policies.clone();
                    fallback_policies.extend(active.snapshot.targets[fallback].policies.clone());
                    let mut seen = std::collections::BTreeSet::new();
                    fallback_policies.retain(|profile| seen.insert(profile.clone()));
                    attempts.push_front((fallback.clone(), fallback_policies));
                    // The budget selected a different model before any trial traffic.
                    record.canary_id = None;
                    record.decisions.push(Decision {
                        stage: policy_name.clone(),
                        verdict: "budget_fallback".into(),
                        reason: format!("budget threshold reached; selected {fallback}"),
                    });
                    rejected = true;
                    break;
                }
                Err(error) => {
                    return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, error.to_string()));
                }
            }
        }
        if rejected {
            continue;
        }
        let reservation = task
            .as_ref()
            .map(|task| {
                if request_reserved {
                    runtime.storage.reserve_additional(&task.id, maximum)
                } else {
                    runtime.storage.reserve(&task.id, maximum)
                }
            })
            .transpose()
            .map_err(|error| {
                let status = if eg_storage::budget_exceeded(&error)
                    || eg_storage::request_allowance_exhausted(&error)
                {
                    StatusCode::PAYMENT_REQUIRED
                } else if eg_storage::state_unavailable(&error) {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::FORBIDDEN
                };
                ApiError(status, error.to_string())
            })?;
        request_reserved = true;
        let mut settlement = Settlement {
            runtime: runtime.clone(),
            reservation,
            wallets,
            maximum,
            actual: None,
            record: record.clone(),
            start: Instant::now(),
            finished: false,
        };
        let scope = crate::cache::scope(identity, &plan.route.name, &name, &active.revision);
        let cache_lookup = if let Some(cache) = &cache_policy {
            Some(crate::cache::lookup(&runtime, &active, cache, &request_value, &scope).await)
        } else {
            None
        };
        let embedding_cost = cache_lookup.as_ref().map(|lookup| lookup.cost).unwrap_or(0);
        if let Some(cached) = cache_lookup
            .as_ref()
            .and_then(|lookup| lookup.response.as_ref())
        {
            settlement.record.status = 200;
            settlement.record.decisions.push(Decision {
                stage: "semantic_cache".into(),
                verdict: "hit".into(),
                reason: "identity-, target- and revision-scoped semantic match".into(),
            });
            settlement.record.input_tokens = cache_lookup
                .as_ref()
                .map(|lookup| lookup.input_tokens)
                .unwrap_or(0);
            settlement.actual = Some(embedding_cost);
            settlement.finished = true;
            return Ok(([("x-easegress-cache", "hit")], axum::Json(cached.clone())).into_response());
        }
        let mut pending = settlement.record.clone();
        pending.status = 102;
        runtime.storage.record(&pending)?;
        let path = if plan.route.strip_prefix {
            parts
                .uri
                .path()
                .strip_prefix(&plan.route.prefix)
                .unwrap_or_default()
        } else {
            parts.uri.path()
        };
        let path = adapted_path.as_deref().unwrap_or(path);
        let rule = route.gateway.as_ref();
        let backend = rule.and_then(|rule| {
            rule.backends.iter().find(|backend| {
                backend.target.as_ref() == Some(&name) || backend.endpoints.contains(&name)
            })
        });
        let rewrite = backend
            .and_then(|backend| backend.rewrite.as_ref())
            .or_else(|| rule.and_then(|rule| rule.rewrite.as_ref()));
        let rewritten = rewrite
            .and_then(|rewrite| rewrite.path.as_ref())
            .map(|change| crate::gateway_http::path(change, path, &route.prefix));
        let path = rewritten.as_deref().unwrap_or(path);

        let mut url = format!(
            "{}/{}",
            target.url.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        if let Some(query) = parts.uri.query() {
            url.push('?');
            url.push_str(query);
        }
        let client = if let Some(client) = active.upstream_clients.get(&name) {
            client
        } else if target.http2_prior_knowledge {
            &runtime.h2c_client
        } else {
            &runtime.client
        };
        let mut builder = client
            .request(parts.method.clone(), &url)
            .timeout(Duration::from_millis(target.timeout_ms));
        let mut request_headers = parts.headers.clone();
        if let Some(backend) = backend {
            crate::gateway_http::edits(&mut request_headers, &backend.request_headers)?;
        }
        for (key, value) in &request_headers {
            if !sensitive_or_hop(key.as_str())
                || (!plan.route.require_token
                    && task.is_none()
                    && matches!(key.as_str(), "authorization" | "x-api-key"))
            {
                builder = builder.header(key, value);
            }
        }
        if rule.is_some() {
            let authority = rewrite
                .and_then(|rewrite| rewrite.hostname.as_deref())
                .or_else(|| crate::gateway_http::authority(&parts.uri, &request_headers));
            if let Some(authority) = authority {
                builder = builder.header("host", authority);
            }
        }
        for (key, value) in &target.headers {
            builder = builder.header(key, value);
        }
        let credential = target
            .credential
            .as_ref()
            .map(|reference| secret(reference))
            .transpose()?;
        ensure!(
            credential.as_ref().is_none_or(|key| !key.is_empty()),
            "upstream credential is empty"
        );
        if let Some(key) = &credential {
            builder = if target.protocol == eg_core::ModelProtocol::Anthropic {
                builder
                    .header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
            } else {
                builder.bearer_auth(key)
            };
        }
        let fallback_builder = builder.try_clone();
        let mut responses_via_chat = false;
        let retry = route.gateway.as_ref().and_then(|rule| rule.retry.as_ref());
        let request = if let Some(upload) = upload.take() {
            if let Some(length) = upload.size_hint().exact() {
                builder = builder.header("content-length", length);
            } else if matches!(
                parts.method,
                axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::CONNECT
            ) {
                // Hyper otherwise treats an unknown-length GET/HEAD body as empty on HTTP/1.
                builder = builder.header("transfer-encoding", "chunked");
            }
            builder.body(reqwest::Body::wrap_stream(upload.into_data_stream()))
        } else {
            builder.body(body)
        };
        let mut upstream = match crate::gateway_http::send(request, retry).await {
            Ok(response) => response,
            Err(error) => {
                if error.is_connect() {
                    settlement.actual = Some(embedding_cost);
                }
                settlement.record.status = if error.is_timeout() { 504 } else { 502 };
                settlement.upstream_failure();
                settlement.record.error = Some("upstream connection failed".into());
                timed_out = error.is_timeout();
                last_error = if timed_out {
                    "upstream timeout".into()
                } else {
                    "upstream connection failed".into()
                };
                record.decisions.push(Decision {
                    stage: name.clone(),
                    verdict: "fallback".into(),
                    reason: last_error.clone(),
                });
                drop(settlement);
                continue;
            }
        };
        if target.kind == eg_core::TargetKind::Model
            && parts.uri.path().ends_with("/responses")
            && target.protocol == eg_core::ModelProtocol::Openai
            && matches!(upstream.status().as_u16(), 404 | 405 | 501)
        {
            let chat = crate::adapter::responses_chat_request(request_value.clone())?;
            let mut request = fallback_builder
                .ok_or_else(|| anyhow::anyhow!("request cannot be retried"))?
                .json(&chat)
                .build()
                .map_err(anyhow::Error::from)?;
            request.url_mut().set_path("/v1/chat/completions");
            upstream = runtime.client.execute(request).await.map_err(|_| {
                ApiError(
                    StatusCode::BAD_GATEWAY,
                    "Chat protocol fallback failed".into(),
                )
            })?;
            responses_via_chat = true;
            record.decisions.push(Decision {
                stage: "protocol".into(),
                verdict: "responses_via_chat".into(),
                reason: "upstream does not expose Responses API".into(),
            });
        }
        if (upstream.status().is_server_error()
            || upstream.status() == StatusCode::TOO_MANY_REQUESTS)
            && !attempts.is_empty()
        {
            settlement.actual = Some(embedding_cost);
            settlement.record.status = upstream.status().as_u16();
            record.decisions.push(Decision {
                stage: name.clone(),
                verdict: "fallback".into(),
                reason: upstream.status().to_string(),
            });
            drop(settlement);
            continue;
        }
        let status = upstream.status();
        settlement.record.status = status.as_u16();
        settlement.record.decisions = record.decisions.clone();
        if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            // Withdraw the candidate as soon as headers arrive, even if the
            // caller never drains the error body. Reported usage still wins.
            settlement.actual = Some(embedding_cost);
            settlement.upstream_failure();
        }
        let mut response = Response::builder().status(status);
        for (name, value) in upstream.headers() {
            if !sensitive_or_hop(name.as_str())
                && !credential.as_ref().is_some_and(|key| {
                    value
                        .as_bytes()
                        .windows(key.len())
                        .any(|part| part == key.as_bytes())
                })
            {
                response = response.header(name, value);
            }
        }
        let content_type = upstream
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let client_protocol = if status.is_success() && target.kind == eg_core::TargetKind::Model {
            crate::adapter::client(parts.uri.path())
        } else {
            crate::adapter::ClientProtocol::Native
        };
        let client_protocol = if client_protocol == crate::adapter::ClientProtocol::Responses
            && target.protocol == eg_core::ModelProtocol::Openai
            && !responses_via_chat
        {
            crate::adapter::ClientProtocol::Native
        } else {
            client_protocol
        };
        let streaming = json_body.get("stream").and_then(Value::as_bool) == Some(true);
        let wire = crate::adapter::Wire::new(
            client_protocol,
            target.protocol.clone(),
            streaming,
            target.model.clone().unwrap_or_default(),
        );
        let content_type = if wire.converts() {
            if streaming {
                "text/event-stream".into()
            } else {
                "application/json".into()
            }
        } else {
            content_type
        };
        response = response.header("content-type", &content_type);
        let target = target.clone();
        let runtime = runtime.clone();
        let active = active.clone();
        let stream = async_stream::stream! {
            let chunks=async_stream::try_stream! {
                let mut wire=wire;
                let mut raw=upstream.bytes_stream();
                while let Some(chunk)=raw.next().await {
                    let output=wire.feed(&chunk.map_err(|_|std::io::Error::other("upstream interrupted"))?).map_err(|error|std::io::Error::other(error.to_string()))?;
                    if !output.is_empty(){yield Bytes::from(output);}
                }
                let output=wire.finish().map_err(|error|std::io::Error::other(error.to_string()))?;
                if !output.is_empty(){yield Bytes::from(output);}
            };
            let chunks: std::pin::Pin<Box<dyn futures_util::Stream<Item=std::result::Result<Bytes,std::io::Error>>+Send>>=Box::pin(chunks);
            futures_util::pin_mut!(chunks);
            let mut inspection=Vec::new();
            let mut token_cursor = 0;
            let needs_redaction=!privacy.is_empty() || policies.iter().any(|name| !active.snapshot.policies[name].redact.is_empty());
            let mut protected=Vec::new();
            let mut complete=true;
            let mut secret_tail=Vec::new();
            while let Some(chunk)=chunks.next().await {
                match chunk {
                    Ok(chunk)=>{
                        if inspection.len()+chunk.len() <= MAX_BODY {
                            inspection.extend_from_slice(&chunk);
                            if target.kind == eg_core::TargetKind::Model && status.is_success()
                                && content_type.contains("event-stream") && chunk.contains(&b'\n')
                                && settlement.record.first_token_ms.is_none()
                                && first_token(&inspection, &mut token_cursor) {
                                settlement.record.first_token_ms=Some(settlement.start.elapsed().as_millis() as u64);
                            }
                        }
                        if needs_redaction {
                            if protected.len()+chunk.len() > MAX_BODY {
                                settlement.record.error=Some("protected response exceeds 4 MiB".into());
                                complete=false;
                                yield Err::<Bytes,std::io::Error>(std::io::Error::other("protected response exceeds 4 MiB"));
                                break;
                            }
                            protected.extend_from_slice(&chunk);
                        } else if let Some(key)=&credential {
                            secret_tail.extend_from_slice(&chunk);
                            let mut cursor=0;
                            while let Some(relative)=secret_tail[cursor..].windows(key.len()).position(|window|window==key.as_bytes()) {
                                let position=cursor+relative;
                                secret_tail.splice(position..position+key.len(),b"[REDACTED]".iter().copied());
                                cursor=position+b"[REDACTED]".len();
                            }
                            let emit=secret_tail.len().saturating_sub(key.len().saturating_sub(1));
                            if emit>0 {yield Ok(Bytes::from(secret_tail.drain(..emit).collect::<Vec<_>>()));}
                        } else {yield Ok(chunk);}
                    }
                    Err(_)=>{
                        if status.is_success() {
                            settlement.upstream_failure();
                        }
                        complete=false;settlement.record.error=Some("upstream stream interrupted".into());
                        yield Err(std::io::Error::other("upstream stream interrupted"));break;
                    }
                }
            }
            if complete {
                if let Some((input,output))=usage(&inspection,&content_type) {
                    settlement.record.input_tokens=input;settlement.record.output_tokens=output;
                    settlement.actual=Some(target.cost(input,output).saturating_add(embedding_cost));
                } else if target.kind != eg_core::TargetKind::Model {settlement.actual=Some(0);}
                if !needs_redaction && !secret_tail.is_empty() {yield Ok(Bytes::from(secret_tail));}
                if needs_redaction {
                    let text=String::from_utf8_lossy(&protected);
                    let mut safe=active.compiled.redact(&policies,&text);
                    if let Some(key)=&credential {safe=safe.replace(key,"[REDACTED]");}
                    if !content_type.contains("event-stream") && !privacy.is_empty() {
                        match privacy.restore(safe) {
                            Ok(restored)=>yield Ok(Bytes::from(restored)),
                            Err(error)=>yield Err(std::io::Error::other(error.to_string())),
                        }
                    }else{yield Ok(Bytes::from(safe));}
                }
                if status.is_success()
                    && let (Some(cache),Some(vector))=(cache_policy,cache_lookup.and_then(|lookup|lookup.vector)) {
                        let mut safe=active.compiled.redact(&policies,&String::from_utf8_lossy(&inspection));
                        if let Some(key)=&credential{safe=safe.replace(key,"[REDACTED]");}
                        if let Ok(value)=serde_json::from_str::<Value>(&safe)&& let Err(error)=crate::cache::store(&runtime,&cache,&scope,vector,&value).await{tracing::warn!(%error,"semantic cache write bypassed");}
                    }
                settlement.finished=true;
            }
            drop(settlement);
            drop(runtime);
        };
        return Ok(response.body(Body::from_stream(stream)).unwrap());
    }
    let status = if route.gateway.is_some() && timed_out {
        StatusCode::GATEWAY_TIMEOUT
    } else {
        StatusCode::BAD_GATEWAY
    };
    Err(ApiError(status, last_error))
}

pub fn ensure_scope(task: &Task, route: &str) -> Result<()> {
    ensure!(
        task.spec.routes.is_empty() || task.spec.routes.contains(route),
        "task cannot access route {route}"
    );
    Ok(())
}
fn ensure_model_shape(target: &Target, value: &Value) -> Result<()> {
    ensure!(value.is_object(), "model requests must be JSON objects");
    // Protocol-native routes preserve all tool deltas and provider extensions.
    if target.protocol == eg_core::ModelProtocol::Anthropic {
        ensure!(
            value.get("messages").is_some(),
            "Anthropic request requires messages"
        );
    }
    Ok(())
}
pub fn sensitive_or_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "x-api-key"
            | "host"
            | "connection"
            | "keep-alive"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "upgrade"
            | "content-length"
            | "accept-encoding"
    )
}
fn first_token(bytes: &[u8], cursor: &mut usize) -> bool {
    while let Some(length) = bytes[*cursor..].iter().position(|byte| *byte == b'\n') {
        let line = &bytes[*cursor..*cursor + length];
        *cursor += length + 1;
        let Some(data) = line.strip_prefix(b"data:") else {
            continue;
        };
        let Ok(event) = serde_json::from_slice::<Value>(data) else {
            continue;
        };
        if [
            "/choices/0/delta/content",
            "/choices/0/delta/tool_calls/0/function/arguments",
            "/delta/text",
            "/delta/partial_json",
            "/delta",
        ]
        .iter()
        .any(|path| {
            event
                .pointer(path)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
        }) {
            return true;
        }
    }
    false
}
fn usage(bytes: &[u8], content_type: &str) -> Option<(u64, u64)> {
    if content_type.contains("event-stream") {
        let mut input = 0;
        let mut output = 0;
        let mut found = false;
        for line in bytes.split(|byte| *byte == b'\n') {
            let Some(data) = line
                .strip_prefix(b"data: ")
                .or_else(|| line.strip_prefix(b"data:"))
            else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(data) else {
                continue;
            };
            if let Some((i, o)) = extract_usage(&value) {
                input = input.max(i);
                output = output.max(o);
                found = true;
            }
        }
        return found.then_some((input, output));
    }
    extract_usage(&serde_json::from_slice::<Value>(bytes).ok()?)
}
fn extract_usage(value: &Value) -> Option<(u64, u64)> {
    let usage = value
        .get("usage")
        .or_else(|| {
            value
                .get("message")
                .and_then(|message| message.get("usage"))
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("usage"))
        })?;
    Some((
        usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    ))
}
struct WalletReservations {
    storage: Arc<Storage>,
    ids: Vec<String>,
    actual: u64,
}
impl WalletReservations {
    fn new(storage: Arc<Storage>) -> Self {
        Self {
            storage,
            ids: Vec::new(),
            actual: 0,
        }
    }
}
impl Drop for WalletReservations {
    fn drop(&mut self) {
        for id in &self.ids {
            if let Err(error) = self.storage.settle_wallet(id, self.actual) {
                tracing::error!(%error,"failed to settle policy budget");
            }
        }
    }
}
async fn enforce_attempt(
    runtime: &Runtime,
    active: &Active,
    policies: &[String],
    evaluated_rates: &mut std::collections::BTreeSet<String>,
    identity: &str,
    route: &str,
    context: &Value,
) -> ApiResult<()> {
    for name in policies {
        if let Some(limit) = active.snapshot.policies[name].requests_per_minute
            && evaluated_rates.insert(name.clone())
        {
            runtime
                .storage
                .rate_limit(&format!("{identity}:{route}:{name}"), limit)
                .map_err(|error| ApiError(StatusCode::TOO_MANY_REQUESTS, error.to_string()))?;
        }
    }
    crate::cache::external_authorization(runtime, active, policies, context).await?;
    Ok(())
}

struct Settlement {
    runtime: Arc<Runtime>,
    reservation: Option<String>,
    wallets: WalletReservations,
    maximum: u64,
    actual: Option<u64>,
    record: FlightRecord,
    start: Instant,
    finished: bool,
}
impl Settlement {
    fn upstream_failure(&self) {
        if let Some(id) = &self.record.canary_id {
            let status = if self.record.status < 400 {
                502
            } else {
                self.record.status
            };
            if let Err(error) = canary::failure(&self.runtime.storage, id, status) {
                tracing::error!(%error, "could not record canary failure");
            }
        }
    }
}
impl Drop for Settlement {
    fn drop(&mut self) {
        let actual = self.actual.unwrap_or(self.maximum);
        if let Some(id) = &self.reservation
            && let Err(error) = self.runtime.storage.settle(id, actual)
        {
            tracing::error!(%error,"failed to settle budget");
        }
        self.wallets.actual = actual;
        self.record.cost_microusd = actual;
        self.record.latency_ms = self.start.elapsed().as_millis() as u64;
        if !self.finished && self.record.error.is_none() {
            self.record.error = Some(if self.actual.is_some() {
                "client disconnected or response incomplete".into()
            } else {
                "client disconnected or response incomplete; reserved cost retained".into()
            });
        }
        if let Some(id) = &self.record.canary_id
            && let Err(error) = canary::finish(&self.runtime.storage, id, &self.record)
        {
            tracing::error!(%error, "could not record canary usage");
        }
        self.runtime.record(&self.record);
    }
}

struct WebSocketRoute<'a> {
    plan: &'a Plan,
    request: &'a axum::http::request::Parts,
}

async fn websocket(
    runtime: Arc<Runtime>,
    active: Arc<Active>,
    task: Option<Task>,
    mut upgrade: WebSocketUpgrade,
    target: Target,
    context: WebSocketRoute<'_>,
    mut record: FlightRecord,
) -> ApiResult<Response> {
    use tokio_tungstenite::tungstenite::{Message as UpMessage, client::IntoClientRequest};
    let plan = context.plan;
    let path = if plan.route.strip_prefix {
        record
            .path
            .strip_prefix(&plan.route.prefix)
            .unwrap_or_default()
    } else {
        &record.path
    };
    let mut url = url::Url::parse(&format!(
        "{}/{}",
        target.url.trim_end_matches('/'),
        path.trim_start_matches('/')
    ))
    .map_err(anyhow::Error::from)?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme).unwrap();
    url.set_query(context.request.uri.query());
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(anyhow::Error::from)?;
    for name in ["origin", "sec-websocket-protocol"] {
        if let Some(value) = context.request.headers.get(name) {
            request.headers_mut().insert(name, value.clone());
        }
    }
    if let Some(reference) = &target.credential {
        request.headers_mut().insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {}", secret(reference)?))
                .map_err(anyhow::Error::from)?,
        );
    }
    let handshake = if let Some(settings) = &target.upstream_tls {
        let stream = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::TcpStream::connect(settings.address),
        )
        .await
        .map_err(anyhow::Error::from)?
        .map_err(anyhow::Error::from)?;
        let connector = tokio_tungstenite::Connector::Rustls(Arc::new(
            crate::gateway_tls::client_config(settings)?,
        ));
        tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(connector))
            .await
    } else {
        tokio_tungstenite::connect_async(request).await
    };
    let (upstream, handshake) = handshake.map_err(|_| {
        ApiError(
            StatusCode::BAD_GATEWAY,
            "WebSocket upstream unavailable".into(),
        )
    })?;
    if let Some(protocol) = handshake
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
    {
        upgrade = upgrade.protocols([protocol.to_owned()]);
    }
    if let Some(task) = task {
        let id = runtime.storage.reserve(&task.id, 0)?;
        runtime.storage.settle(&id, 0)?;
    }
    record.status = 101;
    record.target = Some(plan.targets[0].clone());
    Ok(upgrade.on_upgrade(move |downstream| async move {
        let start = Instant::now();
        let (mut down_tx, mut down_rx) = downstream.split();
        let (mut up_tx, mut up_rx) = upstream.split();
        let send = async {
            while let Some(Ok(message)) = down_rx.next().await {
                let outgoing = match message {
                    Message::Text(v) => UpMessage::Text(v.to_string().into()),
                    Message::Binary(v) => UpMessage::Binary(v),
                    Message::Ping(v) => UpMessage::Ping(v),
                    Message::Pong(v) => UpMessage::Pong(v),
                    Message::Close(_) => UpMessage::Close(None),
                };
                if up_tx.send(outgoing).await.is_err() {
                    break;
                }
            }
        };
        let receive = async {
            while let Some(Ok(message)) = up_rx.next().await {
                let outgoing = match message {
                    UpMessage::Text(v) => Message::Text(v.to_string().into()),
                    UpMessage::Binary(v) => Message::Binary(v),
                    UpMessage::Ping(v) => Message::Ping(v),
                    UpMessage::Pong(v) => Message::Pong(v),
                    UpMessage::Close(_) => Message::Close(None),
                    _ => continue,
                };
                if down_tx.send(outgoing).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {_=send=>{},_=receive=>{}}
        record.latency_ms = start.elapsed().as_millis() as u64;
        runtime.record(&record);
        drop(active);
    }))
}
