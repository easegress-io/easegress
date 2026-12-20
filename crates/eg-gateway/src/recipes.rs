use crate::*;
use axum::{Json, routing::post};
use base64::prelude::*;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    name: String,
    version: String,
    policy: eg_core::Policy,
    component: Option<Component>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Component {
    sha256: String,
    encoded: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    recipe: Recipe,
    routes: Vec<String>,
    #[serde(default)]
    cases: Vec<Value>,
}

pub fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/api/recipes", get(list))
        .route("/api/recipes/stage", post(stage))
        .route("/api/recipes/from-flights", post(saved_tools::stage))
}

async fn list(State(runtime): State<Arc<Runtime>>) -> Json<Value> {
    let active = runtime.active.load();
    let mut recipes:Vec<_>=active.snapshot.policies.iter().filter_map(|(name,policy)|{
        let recipe=policy.recipe.as_ref()?;
        Some(json!({"policy":name,"recipe":recipe,"routes":active.snapshot.routes.iter()
            .filter(|route|route.policies.contains(name)).map(|route|&route.name).collect::<Vec<_>>() }))
    }).collect();
    recipes.extend(active.snapshot.tool_recipes.iter().map(|(name, recipe)| {
        json!({
            "kind":"tool","recipe":{"name":name,"version":recipe.version},
            "routes":[format!("POST /tools/{name}"),format!("saved__{name}")],
            "inputs":recipe.inputs, "description":recipe.description
        })
    }));
    Json(json!(recipes))
}

async fn stage(
    State(runtime): State<Arc<Runtime>>,
    Json(mut input): Json<Stage>,
) -> ApiResult<Json<Value>> {
    let name = input.recipe.name.trim();
    ensure!(
        !name.is_empty()
            && name.len() <= 48
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
        "recipe name uses lowercase letters, digits and hyphens"
    );
    let version: semver::Version = input.recipe.version.parse().map_err(anyhow::Error::from)?;
    ensure!(!input.routes.is_empty(), "choose at least one route");
    ensure!(
        input.recipe.policy.plugin.is_none()
            && input.recipe.policy.plugin_sha256.is_none()
            && input.recipe.policy.recipe.is_none(),
        "recipe component must be packaged inline"
    );
    let active = runtime.active.load_full();
    let policy_name = format!("recipe-{name}");
    ensure!(
        active
            .snapshot
            .policies
            .get(&policy_name)
            .is_none_or(|policy| policy.recipe.is_some()),
        "recipe conflicts with an existing policy name"
    );
    if let Some(installed) = active
        .snapshot
        .policies
        .get(&policy_name)
        .and_then(|policy| policy.recipe.as_ref())
    {
        let installed_version: semver::Version =
            installed.version.parse().map_err(anyhow::Error::from)?;
        ensure!(
            version > installed_version,
            "choose a newer recipe version or roll back from history"
        );
    }
    let enabled: std::collections::BTreeSet<_> = input.routes.iter().collect();
    ensure!(
        enabled.iter().all(|name| active
            .snapshot
            .routes
            .iter()
            .any(|route| &route.name == *name)),
        "unknown recipe route"
    );
    let mut snapshot = active.snapshot.clone();
    for route in &mut snapshot.routes {
        route.policies.retain(|name| name != &policy_name);
        if enabled.contains(&route.name) {
            route.policies.push(policy_name.clone());
        }
    }
    if let Some(component) = &input.recipe.component {
        let data = BASE64_STANDARD
            .decode(&component.encoded)
            .map_err(anyhow::Error::from)?;
        ensure!(
            !data.is_empty() && data.len() <= 2 * 1024 * 1024,
            "component must be between one byte and 2 MiB"
        );
        let calculated = hex::encode(Sha256::digest(&data));
        ensure!(
            calculated == component.sha256,
            "component checksum mismatch"
        );
        let directory = runtime.storage.root().join("recipe-components");
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(anyhow::Error::from)?;
        let directory = tokio::fs::canonicalize(directory)
            .await
            .map_err(anyhow::Error::from)?;
        let artifact = directory.join(format!("{calculated}.wasm"));
        let temporary = directory.join(format!(".{}", Uuid::new_v4().simple()));
        tokio::fs::write(&temporary, data)
            .await
            .map_err(anyhow::Error::from)?;
        if let Err(error) = tokio::fs::rename(&temporary, &artifact).await {
            let _ = tokio::fs::remove_file(&temporary).await;
            let existing = tokio::fs::read(&artifact)
                .await
                .map_err(|_| anyhow::Error::from(error))?;
            ensure!(
                hex::encode(Sha256::digest(existing)) == calculated,
                "component file checksum mismatch"
            );
        }
        input.recipe.policy.plugin = Some(artifact.to_string_lossy().into_owned());
        input.recipe.policy.plugin_sha256 = Some(calculated);
    }
    input.recipe.policy.recipe = Some(eg_core::RecipeVersion {
        name: name.into(),
        version: version.to_string(),
    });
    snapshot.policies.insert(policy_name, input.recipe.policy);
    let cases = if input.cases.is_empty() {
        snapshot.routes.iter().filter(|route|enabled.contains(&route.name)).map(|route|json!({
            "name":format!("Review {}",route.name),
            "method":route.methods.first().map(String::as_str).filter(|method|*method!="*").unwrap_or("GET"),
            "path":route.prefix,"identity":"anonymous","body":{}
        })).collect()
    } else {
        input.cases
    };
    let report = twin::report(&runtime, snapshot, cases)?;
    ensure!(
        report["base_revision"] == active.revision,
        "configuration changed while staging the recipe"
    );
    Ok(Json(report))
}
