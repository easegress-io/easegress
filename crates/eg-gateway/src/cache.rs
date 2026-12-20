use crate::*;
use eg_core::SemanticCache;
use sha2::{Digest, Sha256};

pub struct Lookup {
    pub vector: Option<Vec<f32>>,
    pub response: Option<Value>,
    pub cost: u64,
    pub input_tokens: u64,
}
pub fn policy(active: &Active, policies: &[String]) -> Option<SemanticCache> {
    policies
        .iter()
        .find_map(|name| active.snapshot.policies[name].semantic_cache.clone())
}
pub fn reserve(active: &Active, cache: &SemanticCache, bytes: usize) -> u64 {
    active.snapshot.targets[&cache.embedding_target].cost(bytes as u64, 0)
}
pub fn scope(identity: &str, route: &str, target: &str, revision: &str) -> String {
    hex::encode(Sha256::digest(format!(
        "{identity}\0{route}\0{target}\0{revision}"
    )))
}
pub async fn lookup(
    runtime: &Runtime,
    active: &Active,
    cache: &SemanticCache,
    input: &Value,
    scope: &str,
) -> Lookup {
    let target = &active.snapshot.targets[&cache.embedding_target];
    let mut result = Lookup {
        vector: None,
        response: None,
        cost: reserve(
            active,
            cache,
            serde_json::to_vec(input).unwrap_or_default().len(),
        ),
        input_tokens: 0,
    };
    let operation=async{
        let mut request=runtime.client.post(format!("{}/v1/embeddings",target.url.trim_end_matches('/'))).timeout(Duration::from_secs(10)).json(&json!({"model":target.model.as_deref().unwrap_or("default"),"input":serde_json::to_string(input)?}));
        if let Some(reference)=&target.credential{request=request.bearer_auth(secret(reference)?);}
        let response=request.send().await?;ensure!(response.status().is_success(),"embedding provider rejected cache lookup");
        let value:Value=response.json().await?;
        let vector:Vec<f32>=serde_json::from_value(value["data"][0]["embedding"].clone())?;
        ensure!(!vector.is_empty() && vector.len()<=16384 && vector.iter().all(|v|v.is_finite()),"invalid embedding vector");
        result.input_tokens=value["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
        if value["usage"]["prompt_tokens"].is_u64(){result.cost=target.cost(result.input_tokens,0);}
        result.vector=Some(vector.clone());
        let query=json!({"query":vector,"limit":1,"with_payload":true,"score_threshold":cache.threshold,"filter":{"must":[{"key":"scope","match":{"value":scope}},{"key":"expires","range":{"gt":now_ms()}}]}});
        let response=qdrant(runtime,cache,"POST",&format!("/collections/{}/points/query",cache.collection),query).await?;
        if response.status()==StatusCode::NOT_FOUND{
            let response=qdrant(runtime,cache,"PUT",&format!("/collections/{}",cache.collection),json!({"vectors":{"size":vector.len(),"distance":"Cosine"}})).await?;
            ensure!(response.status().is_success()||response.status()==StatusCode::CONFLICT,"Qdrant collection creation failed");return Ok(());
        }
        ensure!(response.status().is_success(),"Qdrant lookup failed");
        let value:Value=response.json().await?;
        if let Some(payload)=value["result"]["points"].as_array().and_then(|points|points.first()).and_then(|point|point.get("payload")){
            result.response=payload.get("response").cloned();
        }
        Ok::<_,anyhow::Error>(())
    }.await;
    if let Err(error) = operation {
        tracing::warn!(%error,"semantic cache lookup bypassed");
    }
    result
}
pub async fn store(
    runtime: &Runtime,
    cache: &SemanticCache,
    scope: &str,
    vector: Vec<f32>,
    response: &Value,
) -> Result<()> {
    if response["choices"][0]["message"]["tool_calls"].is_array()
        || response["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_use"))
    {
        return Ok(());
    }
    let body = json!({"points":[{"id":Uuid::new_v4().to_string(),"vector":vector,"payload":{"scope":scope,"expires":now_ms()+cache.ttl_seconds as i64*1000,"response":response}}]});
    let response = qdrant(
        runtime,
        cache,
        "PUT",
        &format!("/collections/{}/points?wait=true", cache.collection),
        body,
    )
    .await?;
    ensure!(response.status().is_success(), "Qdrant cache write failed");
    Ok(())
}
async fn qdrant(
    runtime: &Runtime,
    cache: &SemanticCache,
    method: &str,
    path: &str,
    body: Value,
) -> Result<reqwest::Response> {
    let mut request = runtime
        .client
        .request(
            method.parse()?,
            format!("{}{path}", cache.qdrant_url.trim_end_matches('/')),
        )
        .timeout(Duration::from_secs(5))
        .json(&body);
    if let Some(reference) = &cache.credential {
        request = request.header("api-key", secret(reference)?);
    }
    Ok(request.send().await?)
}

pub async fn external_authorization(
    runtime: &Runtime,
    active: &Active,
    policies: &[String],
    context: &Value,
) -> Result<()> {
    for name in policies {
        if let Some(url) = &active.snapshot.policies[name].opa_url {
            let response = runtime
                .client
                .post(url)
                .timeout(Duration::from_secs(5))
                .json(&json!({"input":context}))
                .send()
                .await?;
            ensure!(
                response.status().is_success(),
                "policy {name} authorization provider unavailable"
            );
            let value: Value = response.json().await?;
            ensure!(
                value["result"] == true || value["result"]["allow"] == true,
                "policy {name} authorization denied"
            );
        }
    }
    Ok(())
}
