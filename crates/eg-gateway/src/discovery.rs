use anyhow::Result;
use serde_json::{Value, json};
use std::path::PathBuf;

fn candidates() -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
    vec![
        (
            "claude-desktop",
            "Claude Desktop",
            "Library/Application Support/Claude/claude_desktop_config.json",
            "mcp_stdio",
        ),
        (
            "claude-code",
            "Claude Code",
            ".claude/settings.json",
            "anthropic_base_url",
        ),
        ("codex", "Codex", ".codex/config.toml", "openai_base_url"),
        ("cursor", "Cursor", ".cursor/mcp.json", "mcp_stdio"),
        (
            "vscode",
            "VS Code",
            "Library/Application Support/Code/User/mcp.json",
            "mcp_stdio",
        ),
        ("ollama", "Ollama", ".ollama", "local_model"),
        ("lmstudio", "LM Studio", ".lmstudio", "local_model"),
    ]
}

pub fn scan() -> Vec<Value> {
    let root = home().unwrap_or_default();
    candidates().into_iter().filter_map(|(id,name,path,adapter)|{
        let path=root.join(path);
        path.exists().then(||json!({"id":id,"name":name,"config_path":path,"adapter":adapter,"connected":path.with_extension("easegress-backup").exists()}))
    }).collect()
}
fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("EASEGRESS_CONFIG_HOME")
            .or_else(|| std::env::var_os("HOME"))
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| anyhow::anyhow!("home directory unavailable"))?,
    ))
}
pub async fn scan_all() -> Vec<Value> {
    let mut discovered = scan();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(500))
        .build()
        .unwrap();
    for (id, name, url, path) in [
        (
            "ollama",
            "Ollama",
            std::env::var("EASEGRESS_OLLAMA_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:11434".into()),
            "/api/tags",
        ),
        (
            "lmstudio",
            "LM Studio",
            "http://127.0.0.1:1234".into(),
            "/v1/models",
        ),
    ] {
        let Ok(response) = client.get(format!("{url}{path}")).send().await else {
            continue;
        };
        let Ok(value) = response.json::<Value>().await else {
            continue;
        };
        let models = if id == "ollama" {
            value["models"].as_array().map(|models| {
                models
                    .iter()
                    .filter_map(|model| model["name"].as_str())
                    .collect::<Vec<_>>()
            })
        } else {
            value["data"].as_array().map(|models| {
                models
                    .iter()
                    .filter_map(|model| model["id"].as_str())
                    .collect::<Vec<_>>()
            })
        }
        .unwrap_or_default();
        discovered.retain(|entry| entry["id"] != id);
        discovered.push(json!({"id":id,"name":name,"adapter":"local_model","url":url,"models":models,"running":true,"connected":false}));
    }
    discovered
}

pub fn client_path(id: &str) -> Result<PathBuf> {
    let (_, _, path, adapter) = candidates()
        .into_iter()
        .find(|(name, _, _, _)| *name == id)
        .ok_or_else(|| anyhow::anyhow!("unsupported client"))?;
    ensure!(
        adapter != "local_model",
        "model servers connect through a model target"
    );
    Ok(home()?.join(path))
}
pub fn connect(
    client: &str,
    path: &std::path::Path,
    gateway: &str,
    token: &str,
    restore: bool,
) -> Result<()> {
    let backup = path.with_extension("easegress-backup");
    let managed = path.with_extension("easegress-managed");
    if restore {
        ensure!(
            std::fs::read(path)? == std::fs::read(&managed)?,
            "configuration changed since connection; inspect backup before restoring"
        );
        let original = backup_bytes(&backup)?;
        atomic_write(path, &original)?;
        remove_backup_secret(&backup)?;
        std::fs::remove_file(backup)?;
        std::fs::remove_file(managed)?;
        return Ok(());
    }
    let original = std::fs::read(path)?;
    ensure!(
        !backup.exists(),
        "backup already exists; restore before connecting again"
    );
    let result = match client {
        "claude-code" => {
            let mut config: Value = serde_json::from_slice(&original)?;
            if config.get("env").is_none() {
                config["env"] = json!({});
            }
            config["env"]["ANTHROPIC_BASE_URL"] = json!(gateway);
            config["env"]["ANTHROPIC_AUTH_TOKEN"] = json!(token);
            config["env"]["ANTHROPIC_API_KEY"] = json!(token);
            serde_json::to_vec_pretty(&config)?
        }
        "codex" => {
            let mut config = std::str::from_utf8(&original)?.parse::<toml_edit::DocumentMut>()?;
            config["model_provider"] = toml_edit::value("easegress");
            if let Some(providers) = config
                .get_mut("model_providers")
                .and_then(toml_edit::Item::as_table_mut)
            {
                for (_, provider) in providers.iter_mut() {
                    if let Some(table) = provider.as_table_mut() {
                        table.remove("experimental_bearer_token");
                        table.remove("http_headers");
                    }
                }
            }
            config["model_providers"]["easegress"]["name"] = toml_edit::value("Easegress");
            config["model_providers"]["easegress"]["base_url"] =
                toml_edit::value(format!("{}/v1", gateway.trim_end_matches('/')));
            // Store only a scoped virtual key, so GUI-launched clients need no environment setup.
            config["model_providers"]["easegress"]["experimental_bearer_token"] =
                toml_edit::value(token);
            config.to_string().into_bytes()
        }
        "claude-desktop" | "cursor" | "vscode" => {
            let mut config: Value = serde_json::from_slice(&original)?;
            let key = if client == "vscode" {
                "servers"
            } else {
                "mcpServers"
            };
            config[key] = json!({});
            config[key]["easegress"] = json!({"command":std::env::current_exe()?,"args":["mcp-bridge","--url",format!("{}/mcp",gateway.trim_end_matches('/'))],"env":{"EASEGRESS_TASK_TOKEN":token}});
            serde_json::to_vec_pretty(&config)?
        }
        _ => anyhow::bail!("unsupported client"),
    };
    let backup_name = format!("backup-{}", uuid::Uuid::new_v4().simple());
    let backup_entry = keyring::Entry::new("easegress-v3", &backup_name)?;
    let protected = has_credentials(&original);
    if protected {
        backup_entry.set_password(&hex::encode(&original))?;
        if let Err(error) = write_private(
            &backup,
            &serde_json::to_vec(
                &json!({"easegress_backup_keyring":backup_name,"sha256":eg_storage::token_hash(&hex::encode(&original))}),
            )?,
        ) {
            let _ = backup_entry.delete_credential();
            return Err(error);
        }
    } else {
        write_private(&backup, &original)?;
    }
    if let Err(error) = write_private(&managed, &result).and_then(|_| atomic_write(path, &result)) {
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::remove_file(&managed);
        if protected {
            let _ = backup_entry.delete_credential();
        }
        return Err(error);
    }
    Ok(())
}
fn has_credentials(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    [
        "api_key",
        "api-key",
        "apikey",
        "auth_token",
        "bearer",
        "password",
        "secret",
        "authorization",
        "access_token",
        "refresh_token",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}
fn backup_bytes(path: &std::path::Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path)?;
    if let Ok(value) = serde_json::from_slice::<Value>(&bytes)
        && let Some(name) = value["easegress_backup_keyring"].as_str()
    {
        ensure!(
            name.starts_with("backup-"),
            "invalid protected backup reference"
        );
        let encoded = keyring::Entry::new("easegress-v3", name)?.get_password()?;
        ensure!(
            value["sha256"] == eg_storage::token_hash(&encoded),
            "protected backup integrity check failed"
        );
        return Ok(hex::decode(encoded)?);
    }
    Ok(bytes)
}
fn remove_backup_secret(path: &std::path::Path) -> Result<()> {
    if let Ok(value) = serde_json::from_slice::<Value>(&std::fs::read(path)?)
        && let Some(name) = value["easegress_backup_keyring"].as_str()
    {
        keyring::Entry::new("easegress-v3", name)?.delete_credential()?;
    }
    Ok(())
}

pub struct ImportedTools {
    pub targets: std::collections::BTreeMap<String, eg_core::Target>,
    pub secrets: Vec<(String, String)>,
}
pub fn import_tools(client: &str, path: &std::path::Path) -> Result<ImportedTools> {
    let mut result = ImportedTools {
        targets: Default::default(),
        secrets: vec![],
    };
    if !matches!(client, "claude-desktop" | "cursor" | "vscode") {
        return Ok(result);
    }
    let config: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let key = if client == "vscode" {
        "servers"
    } else {
        "mcpServers"
    };
    for (name, server) in config[key].as_object().into_iter().flatten() {
        if name == "easegress" {
            continue;
        }
        let target_name = format!("{client}-{name}")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>();
        let mut definition = json!({"kind":"tool"});
        if let Some(command) = server["command"].as_str() {
            let mut args = vec![command.to_owned()];
            for argument in server["args"].as_array().into_iter().flatten() {
                args.push(
                    argument
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("MCP command arguments must be strings"))?
                        .into(),
                );
            }
            definition["command"] = json!(args);
            definition["environment"] = json!({});
            for (key, value) in server["env"].as_object().into_iter().flatten() {
                let value = value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("MCP environment values must be strings"))?;
                let reference = format!("import-{}", uuid::Uuid::new_v4().simple());
                result.secrets.push((reference.clone(), value.to_owned()));
                definition["environment"][key] = json!(format!("keyring:{reference}"));
            }
        } else if let Some(url) = server["url"].as_str() {
            definition["url"] = json!(url);
            definition["headers"] = json!({});
            for (key, value) in server["headers"].as_object().into_iter().flatten() {
                let value = value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("MCP headers must be strings"))?;
                if matches!(
                    key.to_ascii_lowercase().as_str(),
                    "authorization" | "x-api-key"
                ) {
                    let reference = format!("import-{}", uuid::Uuid::new_v4().simple());
                    result.secrets.push((
                        reference.clone(),
                        value.strip_prefix("Bearer ").unwrap_or(value).to_owned(),
                    ));
                    definition["credential"] = json!(format!("keyring:{reference}"));
                } else {
                    definition["headers"][key] = json!(value);
                }
            }
        } else {
            anyhow::bail!("MCP server {name} has neither command nor URL");
        }
        ensure!(
            !result.targets.contains_key(&target_name),
            "imported MCP names collide after normalization"
        );
        result
            .targets
            .insert(target_name, serde_json::from_value(definition)?);
    }
    Ok(result)
}
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("easegress-{}", uuid::Uuid::new_v4()));
    write_private(&temporary, bytes)?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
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

pub async fn bridge(url: &str, token: &str) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let client = reqwest::Client::new();
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut output = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        let value: Value = serde_json::from_str(&line)?;
        let response = client
            .post(url)
            .bearer_auth(token)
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
    Ok(())
}
