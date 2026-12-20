// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::*;
use axum::{Json, body::to_bytes};
use eg_core::{
    CapturedField, FieldType, ToolBinding, ToolCapture, ToolRecipe, ToolStep, valid_tool_key,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

const MAX_RESULT: usize = 1024 * 1024;
type Fields = BTreeMap<String, Value>;

pub fn eligible(snapshot: &Snapshot, full: &str) -> bool {
    if !snapshot.recipe_sources.contains(full) {
        return false;
    }
    let Some((name, _)) = full.split_once("__") else {
        return false;
    };
    let target = &snapshot.targets[name];
    snapshot
        .mcp_policies
        .iter()
        .chain(&target.policies)
        .all(|name| {
            let policy = &snapshot.policies[name];
            !policy.denied_tools.contains(full) && !policy.approval_tools.contains(full)
        })
}

fn data(result: &Value) -> Result<Value> {
    ensure!(result["isError"] != true, "upstream tool returned an error");
    if result["structuredContent"].is_object() {
        return Ok(result["structuredContent"].clone());
    }
    let text = result["content"]
        .as_array()
        .and_then(|parts| {
            if parts.len() == 1 {
                parts[0]["text"].as_str()
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow::anyhow!("expected structured content or a single text result"))?;
    match serde_json::from_str::<Value>(text) {
        Ok(object @ Value::Object(_)) => Ok(object),
        _ => Ok(json!({"text":text})),
    }
}

// The capture records equality between fields within one task. Argument
// values, response bodies and provider credentials stay out of the recipe.
fn fields(task: &str, object: &Value) -> Option<BTreeMap<String, CapturedField>> {
    let object = object.as_object()?;
    if object.len() > 64 {
        return None;
    }
    object
        .iter()
        .map(|(key, value)| {
            if !valid_tool_key(key) {
                return None;
            }
            let kind = FieldType::of(value)?;
            let bytes = serde_json::to_vec(&(task, value)).ok()?;
            Some((
                key.clone(),
                CapturedField {
                    kind,
                    fingerprint: hex::encode(Sha256::digest(bytes)),
                },
            ))
        })
        .collect()
}

pub fn capture(task: &str, tool: &str, params: &Value, result: &Value) -> Option<ToolCapture> {
    let arguments = fields(task, params.get("arguments").unwrap_or(&json!({})))?;
    let outputs = fields(task, &data(result).ok()?)?;
    if outputs.is_empty() {
        return None;
    }
    Some(ToolCapture {
        tool: tool.to_owned(),
        arguments,
        outputs,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    name: String,
    version: String,
    description: String,
    trace_ids: Vec<String>,
    #[serde(default)]
    expected_inputs: Option<BTreeSet<String>>,
}

pub async fn stage(
    State(runtime): State<Arc<Runtime>>,
    Json(input): Json<Stage>,
) -> ApiResult<Json<Value>> {
    let base = runtime.active.load_full();
    ensure!(
        (1..=16).contains(&input.trace_ids.len()),
        "select 1 to 16 tool calls"
    );
    let version: semver::Version = input.version.parse().map_err(anyhow::Error::from)?;
    if let Some(previous) = base.snapshot.tool_recipes.get(&input.name) {
        ensure!(
            version > previous.version.parse().map_err(anyhow::Error::from)?,
            "provide a newer tool version"
        );
    }
    let mut calls = Vec::new();
    let mut task_id = None;
    let mut seen = BTreeSet::new();
    let mut last = 0;
    for id in &input.trace_ids {
        ensure!(seen.insert(id), "duplicate trace");
        let record = runtime.storage.flight(id)?;
        ensure!(
            record.revision == base.revision,
            "record again on the current revision"
        );
        let source = record
            .task_id
            .ok_or_else(|| anyhow::anyhow!("missing source task"))?;
        ensure!(
            task_id.as_ref().is_none_or(|id| id == &source),
            "select traces from one task"
        );
        task_id = Some(source);
        ensure!(record.timestamp >= last, "select calls in execution order");
        last = record.timestamp;
        ensure!(
            record.status == 200 && record.error.is_none() && record.path == "/mcp",
            "select successful MCP calls"
        );
        let call = record
            .tool_call
            .ok_or_else(|| anyhow::anyhow!("trace has no reusable tool capture"))?;
        ensure!(
            eligible(&base.snapshot, &call.tool),
            "source tool is restricted"
        );
        calls.push(call);
    }
    let (recipe, samples) = infer(input.version, input.description, &calls);
    recipe.validate(&base.snapshot.recipe_sources)?;
    let mut cases = verify(&recipe, &samples, &calls)?;
    if let Some(expected) = input.expected_inputs {
        let matches = expected.iter().eq(recipe.inputs.keys());
        cases.push(json!({"name":"Match expected parameters", "passed":matches,
            "after":{"allowed":matches, "inputs":recipe.inputs}}));
    }
    let mut snapshot = base.snapshot.clone();
    snapshot.tool_recipes.insert(input.name.clone(), recipe);
    Ok(Json(twin::tool_report(
        &runtime,
        &base,
        snapshot,
        &input.name,
        &input.trace_ids,
        cases,
    )?))
}

fn infer(
    version: String,
    description: String,
    calls: &[ToolCapture],
) -> (ToolRecipe, BTreeMap<String, CapturedField>) {
    let mut inputs = BTreeMap::new();
    let mut steps = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        let mut arguments = BTreeMap::new();
        for (key, value) in &call.arguments {
            // Unify repeated external arguments first. Otherwise infer a
            // dependency only when the field name and its value both match.
            let binding = if inputs.get(key) == Some(value) {
                ToolBinding::Parameter { input: key.clone() }
            } else if let Some(step) = calls[..index]
                .iter()
                .rposition(|previous| previous.outputs.get(key) == Some(value))
            {
                ToolBinding::Result {
                    step,
                    field: key.clone(),
                }
            } else {
                let mut input = key.clone();
                let mut suffix = 2;
                while inputs.get(&input).is_some_and(|field| field != value) {
                    input = format!("{key}_{suffix}");
                    suffix += 1;
                }
                inputs.insert(input.clone(), value.clone());
                ToolBinding::Parameter { input }
            };
            arguments.insert(key.clone(), binding);
        }
        steps.push(ToolStep {
            tool: call.tool.clone(),
            arguments,
            outputs: call
                .outputs
                .iter()
                .map(|(key, value)| (key.clone(), value.kind))
                .collect(),
        });
    }
    (
        ToolRecipe {
            version,
            description,
            steps,
            inputs: inputs
                .iter()
                .map(|(key, value)| (key.clone(), value.kind))
                .collect(),
        },
        inputs,
    )
}

fn bind<T: Clone>(
    step: &ToolStep,
    inputs: &BTreeMap<String, T>,
    outputs: &[BTreeMap<String, T>],
) -> Result<BTreeMap<String, T>> {
    step.arguments
        .iter()
        .map(|(key, source)| {
            let value = match source {
                ToolBinding::Parameter { input } => inputs.get(input),
                ToolBinding::Result { step, field } => {
                    outputs.get(*step).and_then(|output| output.get(field))
                }
            }
            .ok_or_else(|| anyhow::anyhow!("missing binding for {key}"))?;
            Ok((key.clone(), value.clone()))
        })
        .collect()
}

fn validate_inputs(recipe: &ToolRecipe, inputs: &Fields) -> Result<()> {
    ensure!(
        inputs.len() == recipe.inputs.len(),
        "expected the declared tool inputs only"
    );
    for (name, kind) in &recipe.inputs {
        ensure!(
            inputs.get(name).and_then(FieldType::of) == Some(*kind),
            "missing or invalid input {name}"
        );
    }
    Ok(())
}

fn verify(
    recipe: &ToolRecipe,
    samples: &BTreeMap<String, CapturedField>,
    calls: &[ToolCapture],
) -> Result<Vec<Value>> {
    let mut cases = Vec::new();
    let mut outputs = Vec::new();
    for (step, call) in recipe.steps.iter().zip(calls) {
        let replay = bind(step, samples, &outputs)?;
        let matches = replay == call.arguments;
        cases.push(
            json!({"name":format!("Replay {}",step.tool), "passed":matches,
            "after":{"allowed":matches,"bindings":step.arguments}}),
        );
        outputs.push(call.outputs.clone());
    }
    let mut invalid = Fields::new();
    invalid.insert("unexpected".into(), Value::Null);
    let rejected = validate_inputs(recipe, &invalid).is_err();
    cases.push(
        json!({"name":"Reject invalid arguments","passed":rejected,"after":{"allowed":!rejected}}),
    );
    // Exercise the resolver with missing upstream data before granting access.
    for (index, step) in recipe.steps.iter().enumerate() {
        if step
            .arguments
            .values()
            .any(|binding| matches!(binding, ToolBinding::Result { .. }))
        {
            let rejected = bind(step, samples, &[]).is_err();
            cases.push(
                json!({"name":format!("Stop step {} on missing dependency", index + 1),
                "passed":rejected, "after":{"allowed":!rejected}}),
            );
        }
    }
    Ok(cases)
}

fn permitted(
    runtime: &Runtime,
    active: &Active,
    task: &Task,
    name: &str,
    recipe: &ToolRecipe,
) -> Result<bool> {
    let full = format!("saved__{name}");
    if (!task.spec.tools.is_empty() && !task.spec.tools.contains(&full))
        || runtime.storage.tool_denied(&task.spec.identity, &full)?
    {
        return Ok(false);
    }
    for policy in &active.snapshot.mcp_policies {
        let policy = &active.snapshot.policies[policy];
        if policy.denied_tools.contains(&full) || policy.approval_tools.contains(&full) {
            return Ok(false);
        }
    }
    for step in &recipe.steps {
        if !eligible(&active.snapshot, &step.tool)
            || runtime
                .storage
                .tool_denied(&task.spec.identity, &step.tool)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn list(runtime: &Runtime, active: &Active, task: &Task) -> Result<Vec<Value>> {
    let mut tools = Vec::new();
    for (name, recipe) in &active.snapshot.tool_recipes {
        if !permitted(runtime, active, task, name, recipe)? {
            continue;
        }
        let properties: Fields = recipe
            .inputs
            .iter()
            .map(|(name, kind)| (name.clone(), json!({"type":kind})))
            .collect();
        tools.push(json!({
            "name":format!("saved__{name}"),"description":recipe.description,
            "inputSchema":{"type":"object","properties":properties,
                "required":recipe.inputs.keys().collect::<Vec<_>>(),"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        }));
    }
    Ok(tools)
}

pub async fn execute(
    runtime: &Runtime,
    active: &Active,
    task: &Task,
    name: &str,
    arguments: Value,
    parent: &mut FlightRecord,
) -> ApiResult<Value> {
    let recipe = &active.snapshot.tool_recipes[name];
    if !permitted(runtime, active, task, name, recipe)? {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "task cannot call this saved tool".into(),
        ));
    }
    let inputs: Fields = serde_json::from_value(arguments)?;
    validate_inputs(recipe, &inputs)?;
    parent.target = Some(format!("saved__{name}"));
    parent.decisions.push(Decision {
        stage: "recipe".into(),
        verdict: "execute".into(),
        reason: format!("{name}@{}", recipe.version),
    });
    let mut outputs = Vec::new();
    let mut results = Vec::new();
    let mut size = 0;
    for step in &recipe.steps {
        let args = bind(step, &inputs, &outputs)?;
        let params = json!({"name":step.tool,"arguments":args});
        ensure!(
            serde_json::to_vec(&params)?.len() <= MAX_RESULT,
            "tool input exceeds 1 MiB"
        );
        let mut child = flight(active, Some(task), "POST", "/mcp");
        child.parent_trace = Some(parent.id.clone());
        let start = Instant::now();
        // The saved tool grant covers only the reviewed bindings. Every
        // source still runs through its own live policy, quota and redaction.
        let result = mcp::call_source(runtime, active, task, &step.tool, &params, &mut child)
            .await
            .map_err(|error| {
                let status = if eg_storage::request_allowance_exhausted(&error) {
                    StatusCode::TOO_MANY_REQUESTS
                } else if eg_storage::state_unavailable(&error) {
                    StatusCode::SERVICE_UNAVAILABLE
                } else if child.target.is_some() {
                    StatusCode::BAD_GATEWAY
                } else {
                    StatusCode::FORBIDDEN
                };
                ApiError(status, error.to_string())
            })
            .and_then(|value| {
                data(&value)
                    .and_then(|value| project(step, &value))
                    .map_err(|error| ApiError(StatusCode::BAD_GATEWAY, error.to_string()))
            });
        child.latency_ms = start.elapsed().as_millis() as u64;
        child.status = result.as_ref().map_or_else(|e| e.0.as_u16(), |_| 200);
        child.error = result.as_ref().err().map(|e| e.1.clone());
        runtime.record(&child);
        parent.decisions.push(Decision {
            stage: step.tool.clone(),
            verdict: if result.is_ok() { "ok" } else { "failed" }.into(),
            reason: child.id,
        });
        let output = result?;
        size += serde_json::to_vec(&output)?.len();
        ensure!(size <= MAX_RESULT, "combined tool output exceeds 1 MiB");
        results.push(json!({"tool":step.tool,"data":output}));
        outputs.push(output);
    }
    Ok(json!({"results":results}))
}

fn project(step: &ToolStep, data: &Value) -> Result<Fields> {
    step.outputs
        .iter()
        .map(|(name, kind)| {
            ensure!(
                FieldType::of(&data[name]) == Some(*kind),
                "output field {name} changed on {}",
                step.tool
            );
            Ok((name.clone(), data[name].clone()))
        })
        .collect()
}

pub async fn http(
    runtime: &Runtime,
    active: &Active,
    name: &str,
    request: Request,
) -> ApiResult<Response> {
    let task = authenticate(runtime, request.headers(), true)
        .map_err(authentication_error)?
        .unwrap();
    let body = to_bytes(request.into_body(), MAX_RESULT)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "tool input exceeds 1 MiB".into(),
            )
        })?;
    let inputs = serde_json::from_slice(&body)?;
    let mut record = flight(active, Some(&task), "POST", &format!("/tools/{name}"));
    let started = Instant::now();
    let result = execute(runtime, active, &task, name, inputs, &mut record).await;
    let mut response = match result {
        Ok(output) => Json(output).into_response(),
        Err(error) => {
            record.error = Some(error.1.clone());
            error.into_response()
        }
    };
    record.status = response.status().as_u16();
    record.latency_ms = started.elapsed().as_millis() as u64;
    response
        .headers_mut()
        .insert("x-easegress-trace", record.id.parse().unwrap());
    runtime.record(&record);
    Ok(response)
}
