use crate::*;
use sha2::{Digest, Sha256};

pub fn report(runtime: &Runtime, snapshot: Snapshot, supplied: Vec<Value>) -> Result<Value> {
    let candidate = Active::compile(snapshot)?;
    let base = runtime.active.load_full();
    ensure!(
        candidate.snapshot.tool_recipes == base.snapshot.tool_recipes,
        "stage saved tools from flight records"
    );
    let mut cases = supplied;
    for record in runtime.storage.flights(30)? {
        if let Some(replay) = record.replay {
            cases.push(replay);
        }
    }
    let mut results = Vec::new();
    for case in cases {
        let method = case["method"].as_str().unwrap_or("POST");
        let path = case["path"].as_str().unwrap_or("/");
        let identity = case["identity"].as_str().unwrap_or("anonymous");
        let before = inspect_case(&base, method, path, identity, &case);
        let after = inspect_case(&candidate, method, path, identity, &case);
        let expected = case.get("expect").and_then(Value::as_str);
        let passed = match expected {
            Some("allow") => after["allowed"] == true,
            Some("deny") => after["allowed"] == false,
            None => before["allowed"] == after["allowed"],
            Some(_) => false,
        } && case
            .get("expect_target")
            .is_none_or(|expected| after["targets"][0] == *expected)
            && case.get("expect_output").is_none_or(|expected| {
                expected.as_str().is_some_and(|expected| {
                    after["fixture_output"]
                        .as_str()
                        .is_some_and(|output| output.contains(expected))
                })
            })
            && case
                .get("upstream_frames")
                .is_none_or(|_| after["fixture_passed"] == true);
        results.push(json!({"name":case["name"],"method":method,"path":path,"before":before,"after":after,"changed":before!=after,"passed":passed}));
    }
    let failed = results
        .iter()
        .filter(|case| case["passed"] == false)
        .count();
    let id = Uuid::new_v4().to_string();
    let result = json!({"id":id,"base_revision":base.revision,"candidate_revision":candidate.revision,"snapshot":candidate.snapshot,"created":now_ms(),"expires":now_ms()+600_000,"mode":"offline_policy_replay","cases":results,"passed":failed==0,"failures":failed,"limitations":["Checks routing, CEL, request transformation and optional protocol fixtures against isolated compiled snapshots. No upstream requests are sent.","Historical replay requires --capture-bodies. External model quality, side effects and streaming timing require live verification."]});
    remember(runtime, id, result)
}

pub fn tool_report(
    runtime: &Runtime,
    base: &Active,
    snapshot: Snapshot,
    name: &str,
    traces: &[String],
    cases: Vec<Value>,
) -> Result<Value> {
    let candidate = Active::compile(snapshot)?;
    ensure!(
        base.revision == runtime.active.load().revision,
        "configuration changed during replay"
    );
    let failures = cases.iter().filter(|case| case["passed"] != true).count();
    let id = Uuid::new_v4().to_string();
    let created = now_ms();
    let report = json!({
        "id":id, "mode":"offline_tool_replay", "base_revision":base.revision,
        "candidate_revision":candidate.revision, "snapshot":candidate.snapshot,
        "created":created, "expires":created+600_000, "passed":failures==0 && !cases.is_empty(),
        "failures":failures, "cases":cases, "tool":name, "trace_ids":traces,
        "limitations":["Checks recorded argument bindings, input validation and dependencies offline. Live results, permissions and upstream availability are checked at execution."]
    });
    remember(runtime, id, report)
}

fn remember(runtime: &Runtime, id: String, result: Value) -> Result<Value> {
    let mut reports = runtime.reports.lock().unwrap();
    reports.retain(|_, report| report["expires"].as_i64().unwrap_or(0) > now_ms());
    ensure!(reports.len() < 100, "too many pending twin reports");
    reports.insert(id, result.clone());
    Ok(result)
}
pub fn inspect(
    active: &Active,
    method: &str,
    path: &str,
    identity: &str,
    body: &Value,
    host: &str,
) -> Value {
    match plan_for_host(active, method, path, identity, body, host) {
        Ok(plan) => match active.compiled.transform(&plan.policies, body.clone()) {
            Ok(mut transformed) => {
                if let Err(error) = active
                    .compiled
                    .mask(&plan.policies, &mut transformed, "twin")
                {
                    return json!({"allowed":false,"reason":error.to_string()});
                }
                json!({"allowed":true,"route":plan.route.name,"targets":plan.targets,"policies":plan.policies,"decisions":plan.decisions,"transformed_sha256":hex::encode(Sha256::digest(serde_json::to_vec(&transformed).unwrap_or_default()))})
            }
            Err(error) => json!({"allowed":false,"reason":error.to_string()}),
        },
        Err(error) => json!({"allowed":false,"reason":error.to_string()}),
    }
}

fn inspect_case(active: &Active, method: &str, path: &str, identity: &str, case: &Value) -> Value {
    let mut result = inspect(
        active,
        method,
        path,
        identity,
        &case["body"],
        case["host"].as_str().unwrap_or_default(),
    );
    let Some(frames) = case.get("upstream_frames") else {
        return result;
    };
    result["fixture_passed"] = json!(false);
    let Some(name) = result["targets"][0].as_str() else {
        return result;
    };
    let target = &active.snapshot.targets[name];
    let operation = || -> Result<String> {
        let frames = frames
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("upstream_frames must be an array"))?;
        ensure!(frames.len() <= 1000, "too many fixture frames");
        let mut wire = crate::adapter::Wire::new(
            crate::adapter::client(path),
            target.protocol.clone(),
            true,
            target.model.clone().unwrap_or_default(),
        );
        let mut output = Vec::new();
        for frame in frames {
            let data = frame
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("fixture frames must be strings"))?;
            output.extend(wire.feed(data.as_bytes())?);
            ensure!(output.len() <= 512 * 1024, "fixture output exceeds 512 KiB");
        }
        output.extend(wire.finish()?);
        Ok(String::from_utf8(output)?)
    };
    match operation() {
        Ok(output) => {
            result["fixture_passed"] = json!(true);
            result["fixture_output"] = json!(output);
        }
        Err(error) => result["fixture_error"] = json!(error.to_string()),
    }
    result
}
