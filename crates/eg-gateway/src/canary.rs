// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use crate::*;
use axum::{Json, extract::Path, routing::post};
use eg_core::TargetKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/api/twin/canary", get(status).post(start))
        .route("/api/twin/canary/{id}/stop", post(stop))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    report_id: String,
    route: String,
    task_ids: BTreeSet<String>,
    failure_threshold: u32,
    duration_seconds: u32,
    approved: bool,
}

// The model and its activation state change together. A replica compiles it
// once and checks the shared state on every eligible request.
#[derive(Serialize, Deserialize)]
struct Canary {
    id: String,
    base_revision: String,
    candidate_revision: String,
    description: String,
    route: String,
    target_name: String,
    target: Target,
    previous_model: String,
    task_ids: BTreeSet<String>,
    started_at: i64,
    expires_at: i64,
    ended_at: Option<i64>,
    reason: Option<String>,
    failure_threshold: u32,
    failures: u64,
    completed: u64,
    cost_microusd: u64,
    first_token_total_ms: u64,
    first_token_samples: u64,
}

impl Canary {
    fn active(&self) -> bool {
        self.ended_at.is_none() && self.expires_at > now_ms()
    }

    fn end(&mut self, reason: String) {
        self.ended_at = Some(now_ms());
        self.reason = Some(reason);
    }

    fn view(&self) -> Value {
        let expired = self.ended_at.is_none() && !self.active();
        json!({
            "id":self.id, "base_revision":self.base_revision, "candidate_revision":self.candidate_revision,
            "route":self.route, "target":self.target_name, "model":self.target.model,
            "previous_model":self.previous_model, "task_ids":self.task_ids,
            "started_at":self.started_at, "expires_at":self.expires_at,
            "active":self.active(), "ended_at":if expired {Some(self.expires_at)} else {self.ended_at},
            "reason":if expired {Some("expired")} else {self.reason.as_deref()},
            "failure_threshold":self.failure_threshold, "failures":self.failures,
            "completed":self.completed, "cost_microusd":self.cost_microusd,
            "mean_first_token_ms":self.first_token_total_ms.checked_div(self.first_token_samples),
            "first_token_samples":self.first_token_samples
        })
    }

    fn snapshot(&self, base: &Active) -> Result<Snapshot> {
        ensure!(
            base.revision == self.base_revision,
            "active revision changed, rerun Twin"
        );
        let mut snapshot = base.snapshot.clone();
        let route = snapshot
            .routes
            .iter_mut()
            .find(|route| route.name == self.route)
            .ok_or_else(|| anyhow::anyhow!("unknown canary route"))?;
        route.target = Some(self.target_name.clone());
        snapshot
            .targets
            .insert(self.target_name.clone(), self.target.clone());
        snapshot.description.clone_from(&self.description);
        ensure!(
            snapshot.revision() == self.candidate_revision,
            "canary must only change the selected route's model target"
        );
        Ok(snapshot)
    }
}

fn load(storage: &Storage) -> Result<Option<Canary>> {
    Ok(storage
        .canary()?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?)
}

// Each write is conditional on the entire previous state. In-flight reads
// from an older rollout cannot increment or stop its replacement.
fn update(storage: &Storage, change: impl Fn(&mut Canary) -> bool) -> Result<Option<Canary>> {
    while let Some(raw) = storage.canary()? {
        let mut current: Canary = serde_json::from_str(&raw)?;
        if !change(&mut current) {
            return Ok(None);
        }
        if storage.compare_exchange_canary(Some(&raw), &serde_json::to_string(&current)?)? {
            return Ok(Some(current));
        }
    }
    Ok(None)
}

async fn status(State(runtime): State<Arc<Runtime>>) -> ApiResult<Json<Value>> {
    Ok(Json(
        load(&runtime.storage)?.map_or(Value::Null, |current| current.view()),
    ))
}

async fn start(
    State(runtime): State<Arc<Runtime>>,
    Json(input): Json<Start>,
) -> ApiResult<Json<Value>> {
    ensure!(input.approved, "canary requires explicit approval");
    ensure!(
        (1..=100).contains(&input.task_ids.len()),
        "select 1 to 100 tasks"
    );
    ensure!(
        (1..=100).contains(&input.failure_threshold),
        "failure threshold must be 1 to 100"
    );
    ensure!(
        (1..=86400).contains(&input.duration_seconds),
        "duration must be 1 to 86400 seconds"
    );
    let report = admin::checked_report(&runtime, &input.report_id)?;
    let candidate: Snapshot = serde_json::from_value(report["snapshot"].clone())?;
    let base = runtime.active.load_full();
    ensure!(
        report["base_revision"] == base.revision,
        "active revision changed, rerun Twin"
    );
    let (old_name, old) = model(&base.snapshot, &input.route)?;
    let (name, target) = model(&candidate, &input.route)?;
    ensure!(
        old.policies == target.policies,
        "keep target policies unchanged during a model canary"
    );
    ensure!(
        name != old_name || serde_json::to_value(target)? != serde_json::to_value(old)?,
        "select a different model"
    );
    ensure!(
        report["cases"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|case| case["after"]["route"] == input.route
                && case["after"]["targets"][0] == name
                && case["after"]["allowed"] == true),
        "Twin must exercise the selected model route"
    );
    let tasks = runtime.storage.tasks()?;
    for id in &input.task_ids {
        let task = tasks
            .iter()
            .find(|task| task.id == *id && !task.revoked && task.expires_at > now_ms())
            .ok_or_else(|| anyhow::anyhow!("unknown, expired or revoked canary task"))?;
        proxy::ensure_scope(task, &input.route)?;
    }
    let started = now_ms();
    let canary = Canary {
        id: input.report_id,
        base_revision: base.revision.clone(),
        candidate_revision: candidate.revision(),
        description: candidate.description.clone(),
        route: input.route,
        target_name: name.to_owned(),
        target: target.clone(),
        previous_model: old.model.as_deref().unwrap_or(old_name).to_owned(),
        task_ids: input.task_ids,
        started_at: started,
        expires_at: started + i64::from(input.duration_seconds) * 1000,
        ended_at: None,
        reason: None,
        failure_threshold: input.failure_threshold,
        failures: 0,
        completed: 0,
        cost_microusd: 0,
        first_token_total_ms: 0,
        first_token_samples: 0,
    };
    let compiled = Arc::new(Active::compile(canary.snapshot(&base)?)?);
    let _guard = runtime.activation.lock().unwrap();
    ensure!(
        runtime.active.load().revision == base.revision,
        "active revision changed, rerun Twin"
    );
    let raw = runtime.storage.canary()?;
    if let Some(previous) = &raw {
        let previous: Canary = serde_json::from_str(previous)?;
        ensure!(
            !previous.active() && previous.id != canary.id,
            "another canary is active or report already used"
        );
    }
    ensure!(
        runtime
            .storage
            .compare_exchange_canary(raw.as_deref(), &serde_json::to_string(&canary)?)?,
        "canary changed, refresh its status"
    );
    *runtime.canary_snapshot.lock().unwrap() = Some(compiled);
    runtime.reports.lock().unwrap().remove(&canary.id);
    Ok(Json(canary.view()))
}

fn model<'a>(snapshot: &'a Snapshot, route: &str) -> Result<(&'a str, &'a Target)> {
    let name = snapshot
        .routes
        .iter()
        .find(|r| r.name == route && r.gateway.is_none())
        .and_then(|r| r.target.as_deref())
        .ok_or_else(|| anyhow::anyhow!("select a direct model route"))?;
    let target = &snapshot.targets[name];
    ensure!(target.kind == TargetKind::Model, "select a model target");
    Ok((name, target))
}

async fn stop(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let result = update(&runtime.storage, |current| {
        if current.id != id || !current.active() {
            return false;
        }
        current.end("stopped by operator".into());
        true
    })?;
    Ok(Json(
        result
            .ok_or_else(|| anyhow::anyhow!("canary is no longer active"))?
            .view(),
    ))
}

pub fn end_for_revision(storage: &Storage, revision: &str) -> Result<()> {
    update(storage, |current| {
        if current.base_revision != revision || !current.active() {
            return false;
        }
        current.end("base revision changed".into());
        true
    })?;
    Ok(())
}

pub fn select(
    runtime: &Runtime,
    base: Arc<Active>,
    route: &mut Route,
    task: Option<&Task>,
) -> Result<(Arc<Active>, Option<String>)> {
    let Some(task) = task else {
        return Ok((base, None));
    };
    if route.gateway.is_some()
        || !route
            .target
            .as_ref()
            .is_some_and(|name| base.snapshot.targets[name].kind == TargetKind::Model)
    {
        return Ok((base, None));
    }
    let Some(current) = load(&runtime.storage)? else {
        return Ok((base, None));
    };
    if !current.active()
        || current.base_revision != base.revision
        || current.route != route.name
        || !current.task_ids.contains(&task.id)
    {
        return Ok((base, None));
    }
    let mut cache = runtime.canary_snapshot.lock().unwrap();
    let active = match cache.as_ref() {
        Some(cached) if cached.revision == current.candidate_revision => cached.clone(),
        _ => {
            let compiled = Arc::new(Active::compile(current.snapshot(&base)?)?);
            *cache = Some(compiled.clone());
            compiled
        }
    };
    route.target = Some(current.target_name);
    Ok((active, Some(current.id)))
}

pub fn failure(storage: &Storage, id: &str, status: u16) -> Result<()> {
    update(storage, |current| {
        if current.id != id || !current.active() {
            return false;
        }
        current.failures += 1;
        if current.failures >= u64::from(current.failure_threshold) {
            current.end(format!("automatic rollback after upstream HTTP {status}"));
        }
        true
    })?;
    Ok(())
}

pub fn finish(storage: &Storage, id: &str, record: &FlightRecord) -> Result<()> {
    update(storage, |current| {
        if current.id != id {
            return false;
        }
        current.completed += 1;
        current.cost_microusd = current.cost_microusd.saturating_add(record.cost_microusd);
        if let Some(ms) = record.first_token_ms {
            current.first_token_total_ms = current.first_token_total_ms.saturating_add(ms);
            current.first_token_samples += 1;
        }
        true
    })?;
    Ok(())
}
