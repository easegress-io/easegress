use crate::*;
use axum::{body::to_bytes, http::HeaderValue};
use eg_core::TargetKind;
use sha2::{Digest, Sha256};

pub async fn handle(State(runtime): State<Arc<Runtime>>, request: Request) -> Response {
    match process(runtime, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}
async fn process(runtime: Arc<Runtime>, request: Request) -> ApiResult<Response> {
    if request.method() == "GET" {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    if request.method() != "POST" {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let task = authenticate(&runtime, request.headers(), true)
        .map_err(authentication_error)?
        .unwrap();
    if let Some(origin) = request.headers().get("origin") {
        let origin =
            url::Url::parse(origin.to_str().unwrap_or_default()).map_err(anyhow::Error::from)?;
        if !matches!(origin.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "untrusted MCP Origin".into(),
            ));
        }
    }
    let bytes = to_bytes(request.into_body(), 1024 * 1024)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "MCP request too large".into(),
            )
        })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(anyhow::Error::from)?;
    ensure!(value["jsonrpc"] == "2.0", "JSON-RPC 2.0 required");
    let method = value["method"].as_str().unwrap_or_default();
    if method.starts_with("notifications/") {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    let active = runtime.active.load_full();
    let mut record = flight(&active, Some(&task), "POST", "/mcp");
    let started = std::time::Instant::now();
    let operation = dispatch(&runtime, &active, &task, method, &value, &mut record).await;
    record.latency_ms = started.elapsed().as_millis() as u64;
    let response = match operation {
        Ok(result) => {
            record.status = 200;
            json!({"jsonrpc":"2.0","id":id,"result":result})
        }
        Err(error) => {
            record.status = 403;
            record.error = Some(error.to_string());
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":error.to_string()}})
        }
    };
    runtime.record(&record);
    let mut response = axum::Json(response).into_response();
    response.headers_mut().insert(
        "x-easegress-trace",
        HeaderValue::from_str(&record.id).unwrap(),
    );
    Ok(response)
}

fn policies(active: &Active, target: &Target) -> Vec<String> {
    let mut profiles = active.snapshot.mcp_policies.clone();
    profiles.extend(target.policies.clone());
    profiles.sort();
    profiles.dedup();
    profiles
}
fn host(target: &Target) -> Result<String> {
    if target.command.is_some() {
        return Ok("stdio".into());
    }
    Ok(url::Url::parse(&target.url)?
        .host_str()
        .unwrap_or_default()
        .to_string())
}
async fn dispatch(
    runtime: &Runtime,
    active: &Active,
    task: &Task,
    method: &str,
    value: &Value,
    record: &mut FlightRecord,
) -> Result<Value> {
    match method {
        "initialize" => Ok(
            json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"easegress","version":env!("CARGO_PKG_VERSION")}}),
        ),
        "ping" => Ok(json!({})),
        "tools/list" => list_tools(runtime, active, task).await,
        "tools/call" => call_tool(runtime, active, task, &value["params"], record).await,
        _ => anyhow::bail!("unsupported MCP method {method}"),
    }
}
async fn list_tools(runtime: &Runtime, active: &Active, task: &Task) -> Result<Value> {
    let mut tools = saved_tools::list(runtime, active, task)?;
    for (name, target) in &active.snapshot.targets {
        if target.kind != TargetKind::Tool {
            continue;
        }
        if !task.spec.tools.is_empty()
            && !task
                .spec
                .tools
                .iter()
                .any(|t| t.split_once("__").is_some_and(|(server, _)| server == name))
        {
            continue;
        }
        let profiles = policies(active, target);
        let response =
            crate::mcp_session::call(runtime, active, name, task, "tools/list", json!({})).await?;
        for tool in response["tools"].as_array().into_iter().flatten() {
            let Some(original) = tool["name"].as_str() else {
                continue;
            };
            let full = format!("{name}__{original}");
            if runtime.storage.tool_denied(&task.spec.identity, &full)? {
                continue;
            }
            if !task.spec.tools.is_empty() && !task.spec.tools.contains(&full) {
                continue;
            }
            let context = json!({"method":"tools/list","path":"/mcp","identity":task.spec.identity,"task_id":task.id,"body":{"name":full,"arguments":{}}});
            if active
                .compiled
                .permits(
                    &active.snapshot,
                    &profiles,
                    &context,
                    &host(target)?,
                    Some(&full),
                    0,
                )
                .is_err()
            {
                continue;
            }
            let mut tool = tool.clone();
            tool["name"] = json!(full);
            tools.push(tool);
        }
    }
    Ok(json!({"tools":tools}))
}
async fn call_tool(
    runtime: &Runtime,
    active: &Active,
    task: &Task,
    params: &Value,
    record: &mut FlightRecord,
) -> Result<Value> {
    let full = params["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("tool name required"))?;
    if let Some(name) = full.strip_prefix("saved__")
        && active.snapshot.tool_recipes.contains_key(name)
    {
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let result = saved_tools::execute(runtime, active, task, name, arguments, record)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        return Ok(json!({
            "content":[{"type":"text","text":serde_json::to_string(&result)?}],
            "structuredContent":result
        }));
    }
    ensure!(
        task.spec.tools.is_empty() || task.spec.tools.contains(full),
        "task cannot call this tool"
    );
    let result = call_source(runtime, active, task, full, params, record).await?;
    if saved_tools::eligible(&active.snapshot, full) && result["isError"] != true {
        record.tool_call = saved_tools::capture(&task.id, full, params, &result);
    }
    Ok(result)
}

pub(super) async fn call_source(
    runtime: &Runtime,
    active: &Active,
    task: &Task,
    full: &str,
    params: &Value,
    record: &mut FlightRecord,
) -> Result<Value> {
    ensure!(
        !runtime.storage.tool_denied(&task.spec.identity, full)?,
        "tool is permanently denied for this identity"
    );
    let (name, tool) = full
        .split_once("__")
        .ok_or_else(|| anyhow::anyhow!("tool name must be target__tool"))?;
    let target = active
        .snapshot
        .targets
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("unknown tool server"))?;
    ensure!(
        target.kind == TargetKind::Tool,
        "target is not a tool server"
    );
    let profiles = policies(active, target);
    let context = json!({"method":"tools/call","path":"/mcp","identity":task.spec.identity,"task_id":task.id,"body":params});
    let approval_required = active.compiled.permits(
        &active.snapshot,
        &profiles,
        &context,
        &host(target)?,
        Some(full),
        serde_json::to_vec(params)?.len(),
    )?;
    crate::cache::external_authorization(runtime, active, &profiles, &context).await?;
    for name in &profiles {
        if let Some(limit) = active.snapshot.policies[name].requests_per_minute {
            runtime
                .storage
                .rate_limit(&format!("mcp:{}:{name}", task.id), limit)?;
        }
    }
    let params = active.compiled.transform(&profiles, params.clone())?;
    if approval_required {
        let fingerprint = hex::encode(Sha256::digest(serde_json::to_vec(
            &json!({"revision":active.revision,"task":task.id,"params":params}),
        )?));
        let approval = runtime.storage.approval(&fingerprint, &task.id, &params)?;
        let _ = runtime
            .events
            .send(json!({"kind":"approval","approval":approval}));
        match approval["state"].as_str() {
            Some("approved") => runtime
                .storage
                .consume_approval(approval["id"].as_str().unwrap())?,
            Some("denied") => anyhow::bail!("human approval denied"),
            _ => {
                return Ok(
                    json!({"isError":true,"content":[{"type":"text","text":format!("Human approval required. Approval {} is pending. Retry the same call after approval.",approval["id"])}],"_meta":{"easegress/approval":approval}}),
                );
            }
        }
    }
    record.target = Some(name.into());
    record.decisions.push(Decision {
        stage: "tool".into(),
        verdict: "allow".into(),
        reason: full.into(),
    });
    let mut pending = record.clone();
    pending.status = 102;
    runtime.storage.record(&pending)?;
    // A read-only tool has zero monetary cost. Count it before starting I/O
    // so even an interrupted recipe consumes its actual upstream attempts.
    let reservation = runtime.storage.reserve(&task.id, 0)?;
    runtime.storage.settle(&reservation, 0)?;
    let result = crate::mcp_session::call(
        runtime,
        active,
        name,
        task,
        "tools/call",
        json!({"name":tool,"arguments":params["arguments"]}),
    )
    .await;
    let result = result?;
    let mut text = active
        .compiled
        .redact(&profiles, &serde_json::to_string(&result)?);
    if let Some(reference) = &target.credential {
        text = text.replace(&secret(reference)?, "[REDACTED]");
    }
    Ok(serde_json::from_str(&text)?)
}

pub(super) async fn rpc(
    runtime: &Runtime,
    target: &Target,
    session: Option<&str>,
    request: Value,
) -> Result<(Value, Option<String>)> {
    use futures_util::StreamExt;
    let mut builder = runtime
        .client
        .post(&target.url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .timeout(Duration::from_millis(target.timeout_ms))
        .json(&request);
    if let Some(session) = session {
        builder = builder.header("mcp-session-id", session);
    }
    if let Some(reference) = &target.credential {
        builder = builder.bearer_auth(secret(reference)?);
    }
    for (name, value) in &target.headers {
        builder = builder.header(name, value);
    }
    let response = builder
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("MCP upstream connection failed"))?;
    ensure!(
        response.status().is_success(),
        "MCP upstream HTTP {}",
        response.status()
    );
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if response.status() == StatusCode::ACCEPTED || request.get("id").is_none() {
        return Ok((Value::Null, session));
    }
    let sse = response
        .headers()
        .get("content-type")
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(
            &chunk.map_err(|_| anyhow::anyhow!("MCP upstream stream interrupted"))?,
        );
        ensure!(
            bytes.len() <= 4 * 1024 * 1024,
            "MCP upstream response too large"
        );
        if sse {
            for line in bytes.split(|b| *b == b'\n') {
                if let Some(data) = line
                    .strip_prefix(b"data: ")
                    .or_else(|| line.strip_prefix(b"data:"))
                    && let Ok(value) = serde_json::from_slice::<Value>(data)
                    && value.get("id") == request.get("id")
                {
                    return Ok((value, session));
                }
            }
        }
    }
    Ok((serde_json::from_slice(&bytes)?, session))
}
