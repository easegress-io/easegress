use crate::*;
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
};

pub type Sessions =
    std::collections::BTreeMap<(String, String, String), (i64, Arc<tokio::sync::Mutex<Session>>)>;

pub struct Session {
    transport: Option<Transport>,
    next_id: u64,
}
enum Transport {
    Http(Option<String>),
    Stdio {
        child: Box<Child>,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
    },
}
impl Session {
    pub fn new() -> Self {
        Self {
            transport: None,
            next_id: 1,
        }
    }
    pub async fn call(
        &mut self,
        runtime: &Runtime,
        target: &Target,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let operation = async {
            if self.transport.is_none() {
                self.transport = Some(if let Some(command) = &target.command {
                    let mut process = tokio::process::Command::new(&command[0]);
                    process
                        .args(&command[1..])
                        .env_clear()
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .kill_on_drop(true);
                    for name in [
                        "PATH",
                        "HOME",
                        "USER",
                        "TMPDIR",
                        "SystemRoot",
                        "APPDATA",
                        "LOCALAPPDATA",
                    ] {
                        if let Some(value) = std::env::var_os(name) {
                            process.env(name, value);
                        }
                    }
                    for (name, value) in &target.environment {
                        let value = if value.starts_with("env:") || value.starts_with("keyring:") {
                            secret(value)?
                        } else {
                            value.clone()
                        };
                        process.env(name, value);
                    }
                    let mut child = process
                        .spawn()
                        .map_err(|_| anyhow::anyhow!("MCP stdio executable failed to start"))?;
                    let input = child
                        .stdin
                        .take()
                        .ok_or_else(|| anyhow::anyhow!("MCP stdin unavailable"))?;
                    let output = BufReader::new(
                        child
                            .stdout
                            .take()
                            .ok_or_else(|| anyhow::anyhow!("MCP stdout unavailable"))?,
                    );
                    Transport::Stdio {
                        child: Box::new(child),
                        input,
                        output,
                    }
                } else {
                    Transport::Http(None)
                });
                let result=self.rpc(runtime,target,"initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"easegress","version":env!("CARGO_PKG_VERSION")}}),false).await;
                if let Err(error) = result {
                    self.transport = None;
                    return Err(error);
                }
                self.rpc(
                    runtime,
                    target,
                    "notifications/initialized",
                    json!({}),
                    true,
                )
                .await?;
            }
            let response = self.rpc(runtime, target, method, params, false).await?;
            if let Some(error) = response.get("error") {
                anyhow::bail!("MCP upstream rejected request (code {})", error["code"]);
            }
            response
                .get("result")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("MCP response has no result"))
        };
        match tokio::time::timeout(Duration::from_millis(target.timeout_ms), operation).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => {
                self.transport = None;
                Err(error)
            }
            Err(_) => {
                self.transport = None;
                anyhow::bail!("MCP upstream timed out")
            }
        }
    }
    async fn rpc(
        &mut self,
        runtime: &Runtime,
        target: &Target,
        method: &str,
        params: Value,
        notification: bool,
    ) -> Result<Value> {
        let mut request = json!({"jsonrpc":"2.0","method":method,"params":params});
        let id = self.next_id;
        self.next_id += 1;
        if !notification {
            request["id"] = json!(id);
        }
        match self
            .transport
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("MCP session is not initialized"))?
        {
            Transport::Http(session) => {
                let (value, new_session) =
                    crate::mcp::rpc(runtime, target, session.as_deref(), request).await?;
                if new_session.is_some() {
                    *session = new_session;
                }
                Ok(value)
            }
            Transport::Stdio {
                child,
                input,
                output,
            } => {
                ensure!(child.try_wait()?.is_none(), "MCP stdio server exited");
                let bytes = serde_json::to_vec(&request)?;
                input.write_all(&bytes).await?;
                input.write_all(b"\n").await?;
                input.flush().await?;
                if notification {
                    return Ok(Value::Null);
                }
                for _ in 0..1024 {
                    let value = read_line(output).await?;
                    if value["id"] == id {
                        return Ok(value);
                    }
                }
                anyhow::bail!("MCP stdio server exceeded unsolicited message limit")
            }
        }
    }
}
async fn read_line(reader: &mut BufReader<ChildStdout>) -> Result<Value> {
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        ensure!(!available.is_empty(), "MCP stdio server closed its output");
        let newline = available.iter().position(|byte| *byte == b'\n');
        let length = newline.map(|index| index + 1).unwrap_or(available.len());
        ensure!(
            bytes.len() + length <= 4 * 1024 * 1024,
            "MCP stdio response exceeds 4 MiB"
        );
        bytes.extend_from_slice(&available[..length]);
        reader.consume(length);
        if newline.is_some() {
            return Ok(serde_json::from_slice(&bytes)?);
        }
    }
}

pub async fn call(
    runtime: &Runtime,
    active: &Active,
    target_name: &str,
    task: &Task,
    method: &str,
    params: Value,
) -> Result<Value> {
    let target = &active.snapshot.targets[target_name];
    let key = (active.revision.clone(), target_name.into(), task.id.clone());
    let session = {
        let mut sessions = runtime.mcp_sessions.lock().unwrap();
        sessions.retain(|_, (expires, _)| *expires > now_ms());
        ensure!(
            sessions.contains_key(&key) || sessions.len() < 1024,
            "MCP session limit reached"
        );
        sessions
            .entry(key)
            .or_insert_with(|| {
                (
                    task.expires_at,
                    Arc::new(tokio::sync::Mutex::new(Session::new())),
                )
            })
            .1
            .clone()
    };
    session
        .lock()
        .await
        .call(runtime, target, method, params)
        .await
}
