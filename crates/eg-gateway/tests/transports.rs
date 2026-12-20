use anyhow::Result;
use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, Request, Response},
};
use eg_core::Snapshot;
use eg_gateway::{Runtime, gateway_router};
use eg_storage::Storage;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde_json::json;
use std::{convert::Infallible, path::Path, sync::Arc};

#[tokio::test]
async fn grpc_over_http2_keeps_response_trailers() -> Result<()> {
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = upstream.local_addr()?;
    let app = Router::new().fallback(axum::routing::post(|body: Bytes| async move {
        let mut trailers = HeaderMap::new();
        trailers.insert("grpc-status", "0".parse().unwrap());
        let response = StreamBody::new(futures_util::stream::iter([
            Ok::<_, Infallible>(Frame::data(body)),
            Ok(Frame::trailers(trailers)),
        ]));
        Response::builder()
            .header("content-type", "application/grpc")
            .header("trailer", "grpc-status")
            .body(Body::new(response))
            .unwrap()
    }));
    let upstream_task = tokio::spawn(async move { axum::serve(upstream, app).await });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let gateway_address = listener.local_addr()?;
    let snapshot: Snapshot = serde_json::from_value(json!({
        "targets":{"grpc":{"kind":"service","url":format!("http://{address}")}},
        "routes":[{"name":"grpc","prefix":"/fixture.Echo/","methods":["POST"],"target":"grpc","require_token":false}]
    }))?;
    let runtime = Runtime::new(
        snapshot,
        Arc::new(Storage::open(Path::new(":memory:"))?),
        "test-admin".into(),
        None,
        false,
        false,
    )?;
    let gateway_task =
        tokio::spawn(async move { axum::serve(listener, gateway_router(runtime)).await });
    let client: Client<HttpConnector, Body> = Client::builder(TokioExecutor::new())
        .http2_only(true)
        .build_http();
    let payload = Bytes::from_static(b"\x00\x00\x00\x00\x03xyz");
    let request = Request::post(format!("http://{gateway_address}/fixture.Echo/Call"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(Body::from(payload.clone()))?;
    let response =
        tokio::time::timeout(std::time::Duration::from_secs(5), client.request(request)).await??;
    assert_eq!(response.version(), axum::http::Version::HTTP_2);
    let data = response.into_body().collect().await?;
    assert_eq!(data.trailers().unwrap()["grpc-status"], "0");
    assert_eq!(data.to_bytes(), payload);
    gateway_task.abort();
    upstream_task.abort();
    Ok(())
}

#[tokio::test]
async fn websocket_round_trips_binary_frames_through_gateway() -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = upstream.local_addr()?;
    let upstream_task = tokio::spawn(async move {
        let (stream, _) = upstream.accept().await?;
        let mut websocket = tokio_tungstenite::accept_async(stream).await?;
        if let Some(frame) = websocket.next().await {
            websocket.send(frame?).await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let gateway_address = listener.local_addr()?;
    let snapshot: Snapshot = serde_json::from_value(json!({
        "targets":{"echo":{"kind":"service","url":format!("http://{address}")}},
        "routes":[{"name":"socket","prefix":"/echo","methods":["GET"],"target":"echo","require_token":false}]
    }))?;
    let runtime = Runtime::new(
        snapshot,
        Arc::new(Storage::open(Path::new(":memory:"))?),
        "test-admin".into(),
        None,
        false,
        false,
    )?;
    let gateway_task =
        tokio::spawn(async move { axum::serve(listener, gateway_router(runtime)).await });
    let frame = Message::Binary(Bytes::from_static(b"echo over websocket"));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut websocket, _) =
            tokio_tungstenite::connect_async(format!("ws://{gateway_address}/echo")).await?;
        websocket.send(frame.clone()).await?;
        assert_eq!(websocket.next().await.unwrap()?, frame);
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    upstream_task.await??;
    gateway_task.abort();
    Ok(())
}

#[tokio::test]
async fn http3_serves_gateway_traffic_over_quic() -> Result<()> {
    use bytes::Buf;
    let directory = std::env::temp_dir().join(format!("easegress-h3-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory)?;
    let _cleanup = RemoveDirectory(directory.clone());
    let cert = directory.join("test-cert.pem");
    let key = directory.join("test-key.pem");
    let generated = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-keyout",
        ])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .output()?;
    anyhow::ensure!(
        generated.status.success(),
        "test certificate generation failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let udp = std::net::UdpSocket::bind("127.0.0.1:0")?;
    let address = udp.local_addr()?;
    drop(udp);
    let snapshot: Snapshot = serde_json::from_value(json!({
        "listeners":[{"name":"quic","protocol":"http3","bind":address.to_string(),"certificate":cert,"private_key":key}]
    }))?;
    let runtime = Runtime::new(
        snapshot,
        Arc::new(Storage::open(Path::new(":memory:"))?),
        "test-admin".into(),
        None,
        false,
        false,
    )?;
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let local = "127.0.0.1:0".parse()?;
    let server = tokio::spawn(eg_gateway::serve(runtime, local, local, receiver));
    let mut roots = rustls::RootCertStore::empty();
    for certificate in
        rustls_pemfile::certs(&mut std::io::BufReader::new(std::fs::File::open(cert)?))
    {
        roots.add(certificate?)?;
    }
    let mut crypto = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    crypto.alpn_protocols.push(b"h3".to_vec());
    let mut client = quinn::Endpoint::client(local)?;
    client.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(crypto)?,
    )));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let connection = client.connect(address, "localhost")?.await?;
        let (mut driver, mut sender) =
            h3::client::new(h3_quinn::Connection::new(connection)).await?;
        let driver = tokio::spawn(async move {
            futures_util::future::poll_fn(|context| driver.poll_close(context)).await
        });
        let mut stream = sender
            .send_request(
                Request::get(format!("https://localhost:{}/healthz", address.port())).body(())?,
            )
            .await?;
        stream.finish().await?;
        let response = stream.recv_response().await?;
        let mut body = Vec::new();
        while let Some(mut data) = stream.recv_data().await? {
            body.extend_from_slice(&data.copy_to_bytes(data.remaining()));
        }
        assert_eq!(response.status(), 200);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body)?,
            json!({"status":"ready"})
        );
        driver.abort();
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    stop.send(true)?;
    server.await??;
    Ok(())
}

struct RemoveDirectory(std::path::PathBuf);
impl Drop for RemoveDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
