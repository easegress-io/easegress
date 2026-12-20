use anyhow::{Result, ensure};
use clap::{Parser, Subcommand};
use eg_core::Snapshot;
use eg_gateway::Runtime;
use eg_storage::Storage;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

#[derive(Parser)]
#[command(
    name = "eg",
    version,
    about = "Easegress V3 · your AI traffic, under your control"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Reconcile Gateway API resources into K8s Services and Easegress deployments.
    GatewayController {
        #[arg(long, default_value = "easegress.io/gateway-controller")]
        controller_name: String,
        #[arg(long)]
        image: String,
        #[arg(long, default_value = "easegress-gateway-api")]
        account: String,
    },
    /// Start the gateway and local control tower.
    Up {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, default_value = ".easegress")]
        data_dir: PathBuf,
        #[arg(long, default_value = "127.0.0.1:19080")]
        admin: std::net::SocketAddr,
        #[arg(long, default_value = "127.0.0.1:19081")]
        listen: std::net::SocketAddr,
        #[arg(long)]
        capture_bodies: bool,
        #[arg(long)]
        enterprise: bool,
        #[arg(long)]
        redis_url_env: Option<String>,
        #[arg(long, default_value = "default")]
        namespace: String,
        #[arg(long, conflicts_with = "kubernetes_snapshot")]
        control_plane: Option<String>,
        #[arg(long)]
        provider_token: Option<String>,
        #[arg(long)]
        kubernetes_snapshot: Option<String>,
        #[arg(long,conflicts_with_all=["kubernetes_snapshot","control_plane"])]
        kubernetes_gateway: Option<String>,
        #[arg(long)]
        otlp_endpoint: Option<String>,
    },
    /// Compile and validate a snapshot without binding ports or contacting upstreams.
    Check { config: PathBuf },
    /// Inspect a recorded request and its policy decisions.
    Explain {
        trace_id: String,
        #[arg(long, default_value = ".easegress")]
        data_dir: PathBuf,
    },
    /// Run offline policy replay of a recorded request.
    Replay {
        trace_id: String,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, default_value = "http://127.0.0.1:19080")]
        admin: String,
        #[arg(long, default_value = ".easegress")]
        data_dir: PathBuf,
    },
    /// Issue a short-lived task credential.
    Token {
        #[arg(long)]
        identity: String,
        #[arg(long, default_value = "personal")]
        name: String,
        #[arg(long, default_value_t = 3600)]
        ttl: u64,
        #[arg(long)]
        budget_microusd: Option<u64>,
        #[arg(long)]
        route: Vec<String>,
        #[arg(long)]
        tool: Vec<String>,
        #[arg(long, default_value = "http://127.0.0.1:19080")]
        admin: String,
        #[arg(long, default_value = ".easegress")]
        data_dir: PathBuf,
    },
    /// Bridge a stdio MCP client to an authenticated HTTP MCP endpoint.
    McpBridge {
        #[arg(long, default_value = "http://127.0.0.1:19081/mcp")]
        url: String,
        #[arg(long, default_value = "EASEGRESS_TASK_TOKEN")]
        token_env: String,
    },
    /// Connect an AI client through a reversible configuration change.
    Connect {
        client: String,
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "http://127.0.0.1:19081")]
        gateway: String,
        #[arg(long)]
        restore: bool,
        #[arg(long, default_value = "http://127.0.0.1:19080")]
        admin: String,
        #[arg(long, default_value = ".easegress")]
        data_dir: PathBuf,
    },
    /// Store an upstream credential in the operating system's keyring, read from stdin.
    Secret { name: String },
}
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "eg_gateway=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command {
        Command::GatewayController {
            controller_name,
            image,
            account,
        } => {
            eg_gateway::gateway_fleet::run(eg_gateway::gateway_fleet::Fleet {
                controller_name,
                image,
                account,
            })
            .await?;
        }

        Command::Up {
            config,
            data_dir,
            admin,
            listen,
            capture_bodies,
            enterprise,
            redis_url_env,
            namespace,
            control_plane,
            provider_token,
            kubernetes_snapshot,
            kubernetes_gateway,
            otlp_endpoint,
        } => {
            private_dir(&data_dir)?;
            let token_path = data_dir.join("admin.token");
            let token = if token_path.exists() {
                std::fs::read_to_string(&token_path)?.trim().to_string()
            } else {
                let token = format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                );
                write_private(&token_path, token.as_bytes())?;
                token
            };
            ensure!(
                token.len() >= 32,
                "admin token must have at least 32 characters"
            );
            let mut storage = Storage::open(&data_dir.join("easegress.db"))?;
            if let Some(name) = redis_url_env {
                storage = storage.with_redis(
                    &std::env::var(&name)
                        .map_err(|_| anyhow::anyhow!("set {name} to a Redis URL"))?,
                    &namespace,
                )?;
            }
            let storage = Arc::new(storage);
            let mut source_revision = None;
            let mut snapshot = match &config {
                Some(path) => {
                    let source = load(path)?;
                    let revision = source.revision();
                    source_revision = Some(revision.clone());
                    if storage.metadata("source_revision")?.as_deref() == Some(revision.as_str()) {
                        storage.active_snapshot()?.unwrap_or(source)
                    } else {
                        source
                    }
                }
                None => storage.active_snapshot()?.unwrap_or_else(Snapshot::empty),
            };
            let provider = if let Some(url) = control_plane {
                Some(eg_gateway::provider::Provider::ControlPlane {
                    url,
                    token: provider_token,
                })
            } else if let Some(reference) = kubernetes_gateway {
                let (namespace, name) = reference
                    .split_once('/')
                    .ok_or_else(|| anyhow::anyhow!("use --kubernetes-gateway namespace/name"))?;
                Some(eg_gateway::provider::Provider::GatewayApi(
                    eg_gateway::gateway_api::GatewayApi {
                        namespace: namespace.into(),
                        name: name.into(),
                        api: "https://kubernetes.default.svc".into(),
                        token_path: "/var/run/secrets/kubernetes.io/serviceaccount/token".into(),
                        ca_path: "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt".into(),
                    },
                ))
            } else if let Some(reference) = kubernetes_snapshot {
                let (namespace, name) = reference
                    .split_once('/')
                    .ok_or_else(|| anyhow::anyhow!("use --kubernetes-snapshot namespace/name"))?;
                Some(eg_gateway::provider::Provider::Kubernetes {
                    namespace: namespace.into(),
                    name: name.into(),
                    api: "https://kubernetes.default.svc".into(),
                    token_path: "/var/run/secrets/kubernetes.io/serviceaccount/token".into(),
                    ca_path: "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt".into(),
                })
            } else {
                None
            };
            if let Some(provider) = &provider {
                match provider.fetch().await {
                    Ok(remote) => snapshot = remote,
                    Err(error) => {
                        ensure!(
                            storage.active_snapshot()?.is_some(),
                            "configuration source unavailable and no cached snapshot: {error}"
                        );
                        eprintln!("Provider unavailable, using last-known snapshot: {error}");
                    }
                }
            }
            let runtime =
                Runtime::new(snapshot, storage, token, config, capture_bodies, enterprise)?;
            if std::env::var_os("EASEGRESS_DESKTOP_PROXY").is_some() {
                runtime.enable_system_proxy()?;
            }
            if let Some(revision) = source_revision {
                runtime.storage.set_metadata("source_revision", &revision)?;
            }
            eprintln!(
                "Easegress V3\nControl tower  http://{admin}\nGateway        http://{listen}\nAdmin token    {}\nCtrl-C to stop",
                token_path.display()
            );
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            if let Some(provider) = provider {
                provider.start(runtime.clone(), shutdown_rx.clone());
            }
            if let Some(endpoint) = otlp_endpoint {
                eg_gateway::provider::start_otlp(runtime.clone(), endpoint, shutdown_rx.clone());
            }
            tokio::spawn(async move {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{SignalKind, signal};
                    if let Ok(mut terminate) = signal(SignalKind::terminate()) {
                        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{}}
                    } else {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                }
                #[cfg(not(unix))]
                let _ = tokio::signal::ctrl_c().await;
                let _ = shutdown_tx.send(true);
            });
            eg_gateway::serve(runtime, admin, listen, shutdown_rx).await?;
        }
        Command::Check { config } => {
            let active = eg_gateway::Active::compile(load(&config)?)?;
            println!("{}", json!({"valid":true,"revision":active.revision}));
        }
        Command::Explain { trace_id, data_dir } => {
            let db = Storage::open(&data_dir.join("easegress.db"))?;
            println!("{}", serde_json::to_string_pretty(&db.flight(&trace_id)?)?);
        }
        Command::Replay {
            trace_id,
            config,
            admin,
            data_dir,
        } => {
            let client = admin_client(&data_dir)?;
            let result = if let Some(config) = config {
                let db = Storage::open(&data_dir.join("easegress.db"))?;
                let case = db
                    .flight(&trace_id)?
                    .replay
                    .ok_or_else(|| anyhow::anyhow!("trace has no captured body"))?;
                client
                    .post(format!("{admin}/api/twin"))
                    .json(&json!({"snapshot":load(&config)?,"cases":[case]}))
                    .send()
                    .await?
            } else {
                client
                    .post(format!("{admin}/api/flights/{trace_id}/replay"))
                    .json(&json!({}))
                    .send()
                    .await?
            };
            print_response(result).await?;
        }
        Command::Token {
            identity,
            name,
            ttl,
            budget_microusd,
            route,
            tool,
            admin,
            data_dir,
        } => {
            print_response(admin_client(&data_dir)?.post(format!("{admin}/api/tasks")).json(&json!({"identity":identity,"name":name,"expires_in_seconds":ttl,"budget_microusd":budget_microusd,"routes":route,"tools":tool})).send().await?).await?;
        }
        Command::McpBridge { url, token_env } => {
            let token = std::env::var(&token_env)
                .map_err(|_| anyhow::anyhow!("set {token_env} to a task token"))?;
            let client = reqwest::Client::new();
            let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
            let mut output = tokio::io::stdout();
            while let Some(line) = lines.next_line().await? {
                let value: Value = serde_json::from_str(&line)?;
                let response = client
                    .post(&url)
                    .bearer_auth(&token)
                    .json(&value)
                    .send()
                    .await?;
                if value.get("id").is_some() {
                    let text = response.error_for_status()?.text().await?;
                    output.write_all(text.as_bytes()).await?;
                    output.write_all(b"\n").await?;
                    output.flush().await?;
                }
            }
        }
        Command::Connect {
            client,
            config,
            gateway,
            restore,
            admin,
            data_dir,
        } => {
            let token = std::env::var("EASEGRESS_TASK_TOKEN").ok();
            let body =
                json!({"config_path":config,"gateway":gateway,"restore":restore,"token":token});
            print_response(
                admin_client(&data_dir)?
                    .post(format!("{admin}/api/discovery/{client}/connect"))
                    .json(&body)
                    .send()
                    .await?,
            )
            .await?;
        }
        Command::Secret { name } => {
            use std::io::Read;
            let mut value = String::new();
            std::io::stdin().read_to_string(&mut value)?;
            keyring::Entry::new("easegress-v3", &name)?
                .set_password(value.trim_end_matches(['\n', '\r']))?;
            println!("keyring:{name}");
        }
    }
    Ok(())
}
fn load(path: &Path) -> Result<Snapshot> {
    Ok(serde_yaml::from_slice(&std::fs::read(path)?)?)
}
fn admin_client(data_dir: &Path) -> Result<reqwest::Client> {
    let token = std::fs::read_to_string(data_dir.join("admin.token"))?;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {}", token.trim()).parse()?);
    Ok(reqwest::Client::builder()
        .default_headers(headers)
        .build()?)
}
async fn print_response(response: reqwest::Response) -> Result<()> {
    let status = response.status();
    let text = response.text().await?;
    ensure!(status.is_success(), "HTTP {status}: {text}");
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::from_str::<Value>(&text)?)?
    );
    Ok(())
}
fn private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
