use crate::*;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use std::time::Instant;
use tower::ServiceExt;

pub async fn grpc(
    runtime: Arc<Runtime>,
    active: Arc<Active>,
    task: Option<Task>,
    request: Request,
    record: &mut FlightRecord,
) -> ApiResult<Response> {
    let identity = task
        .as_ref()
        .map(|task| task.spec.identity.as_str())
        .unwrap_or("anonymous");
    let route = crate::gateway_http::find_route(&active, &request)
        .ok_or_else(|| anyhow::anyhow!("no gRPC route matched"))?;
    let planned = plan_selected(
        &active,
        route,
        request.method().as_str(),
        request.uri().path(),
        identity,
        &Value::Null,
    )?;
    if let Some(task) = &task {
        crate::proxy::ensure_scope(task, &planned.route.name)?;
    }
    crate::cache::external_authorization(&runtime,&active,&planned.policies,&json!({"identity":identity,"path":request.uri().path(),"method":request.method().as_str()})).await?;
    let target = &active.snapshot.targets[&planned.targets[0]];
    ensure!(
        target.kind == eg_core::TargetKind::Service || target.kind == eg_core::TargetKind::Egress,
        "gRPC requires a service or egress target"
    );
    for policy in &planned.policies {
        let policy = &active.snapshot.policies[policy];
        ensure!(
            policy.redact.is_empty() && policy.plugin.is_none(),
            "gRPC binary streams require protocol-aware policies"
        );
    }
    let (mut parts, body) = request.into_parts();
    let path = if planned.route.strip_prefix {
        parts
            .uri
            .path()
            .strip_prefix(&planned.route.prefix)
            .unwrap_or_default()
    } else {
        parts.uri.path()
    };
    let uri = format!(
        "{}/{}",
        target.url.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    parts.uri = uri.parse().map_err(anyhow::Error::from)?;
    parts.version = axum::http::Version::HTTP_2;
    let headers = parts.headers.keys().cloned().collect::<Vec<_>>();
    for name in headers {
        if crate::proxy::sensitive_or_hop(name.as_str()) {
            parts.headers.remove(name);
        }
    }
    if let Some(rule) = &route.gateway {
        crate::gateway_http::edits(&mut parts.headers, &rule.request_headers)?;
    }
    parts.headers.insert("te", "trailers".parse().unwrap());
    if let Some(reference) = &target.credential {
        parts.headers.insert(
            "authorization",
            format!("Bearer {}", secret(reference)?)
                .parse()
                .map_err(anyhow::Error::from)?,
        );
    }
    for (name, value) in &target.headers {
        parts.headers.insert(
            name.parse::<axum::http::HeaderName>()
                .map_err(anyhow::Error::from)?,
            value.parse().map_err(anyhow::Error::from)?,
        );
    }
    let settings = target.upstream_tls.as_ref();
    let tls = if let Some(settings) = settings {
        crate::gateway_tls::client_config(settings)?
    } else {
        rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth()
    };
    let address = settings.map(|tls| tls.address);
    let resolver = tower::service_fn(
        move |name: hyper_util::client::legacy::connect::dns::Name| async move {
            if let Some(address) = address {
                Ok::<_, std::io::Error>(vec![address].into_iter())
            } else {
                Ok(tokio::net::lookup_host((name.as_str(), 0))
                    .await?
                    .collect::<Vec<_>>()
                    .into_iter())
            }
        },
    );
    let mut http = hyper_util::client::legacy::connect::HttpConnector::new_with_resolver(resolver);
    http.enforce_http(false);
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http2()
        .wrap_connector(http);
    let client: hyper_util::client::legacy::Client<_, Body> =
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .http2_only(true)
            .build(connector);
    let reservation = task
        .as_ref()
        .map(|task| runtime.storage.reserve(&task.id, 0))
        .transpose()?;
    if let Some(id) = reservation {
        runtime.storage.settle(&id, 0)?;
    }
    let response = tokio::time::timeout(
        Duration::from_millis(target.timeout_ms),
        client.request(Request::from_parts(parts, body)),
    )
    .await
    .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT, "gRPC upstream timeout".into()))?
    .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "gRPC upstream unavailable".into()))?;
    record.status = response.status().as_u16();
    record.route = Some(planned.route.name);
    record.target = Some(planned.targets[0].clone());
    record.decisions = planned.decisions;
    let record = record.clone();
    let (parts, mut body) = response.into_parts();
    let stream = async_stream::stream! {
        let mut guard=GrpcRecord{runtime,record:record.clone(),start:Instant::now()};
        while let Some(frame)=body.frame().await {
            match frame {
                Ok(frame)=>{if let Some(trailers)=frame.trailers_ref()&& trailers.get("grpc-status").is_some_and(|v|v!="0"){guard.record.error=Some("gRPC status indicates failure".into());}yield Ok::<_,std::io::Error>(frame);},
                Err(_)=>{yield Err(std::io::Error::other("gRPC stream interrupted"));break;}
            }
        }
    };
    Ok(Response::from_parts(
        parts,
        Body::new(http_body_util::StreamBody::new(stream)),
    ))
}
struct GrpcRecord {
    runtime: Arc<Runtime>,
    record: FlightRecord,
    start: Instant,
}
impl Drop for GrpcRecord {
    fn drop(&mut self) {
        self.record.latency_ms = self.start.elapsed().as_millis() as u64;
        self.runtime.record(&self.record);
    }
}

pub async fn http3(
    runtime: Arc<Runtime>,
    bind: std::net::SocketAddr,
    certificate: String,
    private_key: String,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    use bytes::Buf;
    let certs = rustls_pemfile::certs(&mut std::io::BufReader::new(std::fs::File::open(
        certificate,
    )?))
    .collect::<Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(std::fs::File::open(
        private_key,
    )?))?
    .ok_or_else(|| anyhow::anyhow!("TLS key not found"))?;
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let endpoint =
        quinn::Endpoint::server(quinn::ServerConfig::with_crypto(Arc::new(crypto)), bind)?;
    loop {
        let incoming = tokio::select! {_=stop.changed()=>break,incoming=endpoint.accept()=>match incoming{Some(incoming)=>incoming,None=>break}};
        let router = gateway_router(runtime.clone());
        tokio::spawn(async move {
            let run = async {
                let connection = incoming.await?;
                let mut h3 =
                    h3::server::Connection::new(h3_quinn::Connection::new(connection)).await?;
                while let Some(resolver) = h3.accept().await? {
                    let (request, stream) = resolver.resolve_request().await?;
                    let router = router.clone();
                    tokio::spawn(async move {
                        let run = async {
                            let (parts, _) = request.into_parts();
                            let (mut stream, mut incoming) = stream.split();
                            let body = Body::from_stream(async_stream::stream! {
                                loop {
                                    match incoming.recv_data().await {
                                        Ok(Some(mut data)) => yield Ok(data.copy_to_bytes(data.remaining())),
                                        Ok(None) => break,
                                        Err(error) => {
                                            yield Err(error);
                                            break;
                                        }
                                    }
                                }
                            });
                            let response = router.oneshot(Request::from_parts(parts, body)).await?;
                            let (parts, body) = response.into_parts();
                            stream
                                .send_response(axum::http::Response::from_parts(parts, ()))
                                .await?;
                            let mut body = body.into_data_stream();
                            while let Some(chunk) = body.next().await {
                                stream.send_data(chunk?).await?;
                            }
                            stream.finish().await?;
                            Ok::<_, anyhow::Error>(())
                        };
                        if let Err(error) = run.await {
                            tracing::warn!(%error,"HTTP/3 request ended");
                        }
                    });
                }
                Ok::<_, anyhow::Error>(())
            };
            if let Err(error) = run.await {
                tracing::warn!(%error,"HTTP/3 connection ended");
            }
        });
    }
    endpoint.close(0u32.into(), b"server stopped");
    Ok(())
}
