use crate::*;

pub enum Provider {
    GatewayApi(crate::gateway_api::GatewayApi),
    ControlPlane {
        url: String,
        token: Option<String>,
    },
    Kubernetes {
        namespace: String,
        name: String,
        api: String,
        token_path: PathBuf,
        ca_path: PathBuf,
    },
}
impl Provider {
    pub async fn fetch(&self) -> Result<Snapshot> {
        let (response, snapshot) = match self {
            Self::GatewayApi(provider) => return provider.fetch().await,
            Self::ControlPlane { url, token } => {
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()?;
                let mut request = client.get(format!("{}/api/snapshot", url.trim_end_matches('/')));
                if let Some(reference) = token {
                    request = request.bearer_auth(secret(reference)?);
                }
                (request.send().await?, "snapshot")
            }
            Self::Kubernetes {
                namespace,
                name,
                api,
                token_path,
                ca_path,
            } => {
                let certificate = reqwest::Certificate::from_pem(&tokio::fs::read(ca_path).await?)?;
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .add_root_certificate(certificate)
                    .timeout(Duration::from_secs(10))
                    .build()?;
                let token = tokio::fs::read_to_string(token_path).await?;
                let url = format!(
                    "{api}/apis/gateway.easegress.io/v1alpha1/namespaces/{namespace}/snapshots/{name}"
                );
                (
                    client.get(url).bearer_auth(token.trim()).send().await?,
                    "spec",
                )
            }
        };
        ensure!(
            response.status().is_success(),
            "configuration provider HTTP {}",
            response.status()
        );
        let value: Value = response.json().await?;
        let value = if snapshot == "spec" {
            value["spec"]["snapshot"].clone()
        } else {
            value["snapshot"].clone()
        };
        let snapshot: Snapshot = serde_json::from_value(value)?;
        Active::compile(snapshot.clone())?;
        Ok(snapshot)
    }
    pub fn start(self, runtime: Arc<Runtime>, mut shutdown: watch::Receiver<bool>) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            loop {
                tokio::select! {_=shutdown.changed()=>break,_=interval.tick()=>{}}
                match self.fetch().await {
                    Ok(snapshot) => {
                        let expected = runtime.active.load().revision.clone();
                        if snapshot.revision() == expected {
                            continue;
                        }
                        match runtime.activate(snapshot, &expected) {
                            Ok(revision) => {
                                let _ = runtime
                                    .events
                                    .send(json!({"kind":"provider_synced","revision":revision}));
                            }
                            Err(error) => {
                                tracing::warn!(%error,"provider snapshot rejected");
                                let _ = runtime
                                    .events
                                    .send(json!({"kind":"config_error","error":error.to_string()}));
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error,"configuration provider unavailable, retaining last valid snapshot");
                        let _ = runtime
                            .events
                            .send(json!({"kind":"provider_degraded","reason":error.to_string()}));
                    }
                }
            }
        });
    }
}

pub fn start_otlp(runtime: Arc<Runtime>, endpoint: String, mut shutdown: watch::Receiver<bool>) {
    let mut events = runtime.events.subscribe();
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {_=shutdown.changed()=>break,event=events.recv()=>match event {Ok(value)=>value,Err(broadcast::error::RecvError::Lagged(count))=>{tracing::warn!(count,"OTLP exporter fell behind");continue;},Err(_)=>break}};
            if event["kind"] != "flight" {
                continue;
            }
            let Ok(flight) = serde_json::from_value::<FlightRecord>(event["flight"].clone()) else {
                continue;
            };
            let trace = flight.id.replace('-', "");
            let attributes = vec![
                json!({"key":"http.request.method","value":{"stringValue":flight.method}}),
                json!({"key":"url.path","value":{"stringValue":flight.path}}),
                json!({"key":"http.response.status_code","value":{"intValue":flight.status.to_string()}}),
                json!({"key":"easegress.snapshot.revision","value":{"stringValue":flight.revision}}),
                json!({"key":"easegress.identity","value":{"stringValue":flight.identity}}),
                json!({"key":"easegress.cost_microusd","value":{"intValue":flight.cost_microusd.to_string()}}),
                json!({"key":"easegress.input_tokens","value":{"intValue":flight.input_tokens.to_string()}}),
                json!({"key":"easegress.output_tokens","value":{"intValue":flight.output_tokens.to_string()}}),
            ];
            let payload = json!({"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"easegress-v3"}}]},"scopeSpans":[{"scope":{"name":"easegress"},"spans":[{"traceId":trace,"spanId":&trace[..16],"name":format!("{} {}",flight.method,flight.route.unwrap_or_else(||"unmatched".into())),"kind":2,"startTimeUnixNano":(flight.timestamp as u64*1_000_000).to_string(),"endTimeUnixNano":((flight.timestamp as u64+flight.latency_ms)*1_000_000).to_string(),"attributes":attributes,"status":{"code":if flight.status>=400 || flight.error.is_some(){2}else{1}},"events":flight.decisions.iter().map(|d|json!({"name":d.stage,"timeUnixNano":(flight.timestamp as u64*1_000_000).to_string(),"attributes":[{"key":"verdict","value":{"stringValue":d.verdict}},{"key":"reason","value":{"stringValue":d.reason}}]})).collect::<Vec<_>>()}]}]}]});
            match runtime
                .client
                .post(&endpoint)
                .timeout(Duration::from_secs(5))
                .json(&payload)
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {}
                Ok(response) => tracing::warn!(status=%response.status(),"OTLP export rejected"),
                Err(_) => tracing::warn!("OTLP collector unavailable"),
            }
        }
    });
}
