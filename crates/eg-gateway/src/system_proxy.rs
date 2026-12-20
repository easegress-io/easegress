use crate::*;
use axum::{Json, http::uri::Authority, routing::post};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};

const PAC_URL: &str = "http://127.0.0.1:19082/proxy.pac";
const SETTING: &str = "system_proxy_restore";
const HOSTS: &str = "system_proxy_hosts";

#[derive(Clone, Default, Deserialize, Serialize)]
struct Configuration {
    #[serde(default)]
    authorities: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Restore {
    service: Option<String>,
    previous: PlatformSetting,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
struct PlatformSetting {
    mode: String,
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configure {
    authorities: Vec<String>,
    #[serde(default)]
    service: Option<String>,
}

pub struct SystemProxy {
    config: Mutex<Configuration>,
    changes: Mutex<()>,
}
impl SystemProxy {
    pub fn load(storage: &Storage) -> Result<Self> {
        let config = storage
            .metadata(HOSTS)?
            .map(|data| serde_json::from_str(&data))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            config: Mutex::new(config),
            changes: Mutex::new(()),
        })
    }
}

pub fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/api/system-proxy", get(status).post(enable))
        .route("/api/system-proxy/restore", post(restore))
}

fn available(runtime: &Runtime) -> ApiResult<&SystemProxy> {
    runtime.system_proxy.get().ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "system proxy is available in the desktop app".into(),
        )
    })
}

async fn status(State(runtime): State<Arc<Runtime>>) -> ApiResult<Json<Value>> {
    let proxy = available(&runtime)?;
    let restore = runtime
        .storage
        .metadata(SETTING)?
        .filter(|value| !value.is_empty());
    let services = if cfg!(target_os = "macos") {
        mac_services().unwrap_or_default()
    } else {
        vec![]
    };
    Ok(Json(
        json!({"enabled":restore.is_some(),"authorities":proxy.config.lock().unwrap().authorities,"services":services}),
    ))
}

async fn enable(
    State(runtime): State<Arc<Runtime>>,
    Json(input): Json<Configure>,
) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || configure(&runtime, input))
        .await
        .map_err(anyhow::Error::from)?
}

fn configure(runtime: &Runtime, input: Configure) -> ApiResult<Json<Value>> {
    let proxy = available(runtime)?;
    let _change = proxy.changes.lock().unwrap();
    ensure!(
        !input.authorities.is_empty() && input.authorities.len() <= 100,
        "choose between 1 and 100 destination hosts"
    );
    let mut authorities = Vec::new();
    for authority in input.authorities {
        let authority: Authority = authority
            .to_ascii_lowercase()
            .parse()
            .map_err(anyhow::Error::from)?;
        ensure!(
            !authority.as_str().contains('@') && !authority.host().contains('*'),
            "use exact host names, optionally followed by a port"
        );
        ensure!(
            authority
                .port_u16()
                .is_none_or(|port| port > 0 && !matches!(port, 19080..=19082)),
            "invalid proxy port"
        );
        authorities.push(authority.to_string());
    }
    authorities.sort();
    authorities.dedup();
    let new = Configuration { authorities };
    if let Some(previous) = runtime
        .storage
        .metadata(SETTING)?
        .filter(|value| !value.is_empty())
    {
        let previous: Restore = serde_json::from_str(&previous)?;
        ensure!(
            previous.service == input.service,
            "restore the current service before selecting another"
        );
        ensure!(
            current(input.service.as_deref())? == managed(),
            "system settings changed; restore them manually before taking over again"
        );
    } else {
        let state = Restore {
            previous: current(input.service.as_deref())?,
            service: input.service.clone(),
        };
        // Store the previous values before writing platform settings.
        runtime
            .storage
            .set_metadata(SETTING, &serde_json::to_string(&state)?)?;
        if let Err(error) = set(input.service.as_deref(), &managed()) {
            if set(input.service.as_deref(), &state.previous).is_ok() {
                let _ = runtime.storage.set_metadata(SETTING, "");
            }
            return Err(error.into());
        }
    }
    runtime
        .storage
        .set_metadata(HOSTS, &serde_json::to_string(&new)?)?;
    *proxy.config.lock().unwrap() = new;
    Ok(Json(json!({"enabled":true})))
}

pub fn restore_platform(runtime: &Runtime) -> ApiResult<()> {
    let proxy = available(runtime)?;
    let _change = proxy.changes.lock().unwrap();
    let Some(saved) = runtime
        .storage
        .metadata(SETTING)?
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let saved: Restore = serde_json::from_str(&saved)?;
    let actual = current(saved.service.as_deref())?;
    ensure!(
        actual == managed() || actual == saved.previous,
        "system proxy was edited externally; existing settings were preserved"
    );
    if actual != saved.previous {
        set(saved.service.as_deref(), &saved.previous)?;
    }
    runtime.storage.set_metadata(SETTING, "")?;
    runtime.storage.set_metadata(HOSTS, "{}")?;
    *proxy.config.lock().unwrap() = Configuration::default();
    Ok(())
}

async fn restore(State(runtime): State<Arc<Runtime>>) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || restore_platform(&runtime))
        .await
        .map_err(anyhow::Error::from)??;
    Ok(Json(json!({"enabled":false})))
}

fn managed() -> PlatformSetting {
    let mode = if cfg!(target_os = "linux") {
        "'auto'"
    } else {
        "on"
    };
    PlatformSetting {
        mode: mode.into(),
        url: Some(PAC_URL.into()),
    }
}

fn command(program: &str, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new(program).args(args).output()?;
    ensure!(
        output.status.success(),
        "{program} {} failed ({})",
        args.first().unwrap_or(&""),
        output.status
    );
    Ok(String::from_utf8(output.stdout)?.trim().into())
}
fn mac_services() -> Result<Vec<String>> {
    Ok(
        command("/usr/sbin/networksetup", &["-listallnetworkservices"])?
            .lines()
            .skip(1)
            .filter(|line| !line.starts_with('*'))
            .map(str::to_owned)
            .collect(),
    )
}

#[cfg(target_os = "macos")]
fn current(service: Option<&str>) -> Result<PlatformSetting> {
    let service = service.ok_or_else(|| anyhow::anyhow!("choose a macOS network service"))?;
    ensure!(
        mac_services()?.iter().any(|name| name == service),
        "unknown network service"
    );
    let value = command("/usr/sbin/networksetup", &["-getautoproxyurl", service])?;
    let url = value
        .lines()
        .find_map(|line| line.strip_prefix("URL: "))
        .filter(|url| !matches!(*url, "(null)" | ""))
        .map(str::to_owned);
    let enabled = value.lines().any(|line| line == "Enabled: Yes");
    Ok(PlatformSetting {
        mode: if enabled { "on" } else { "off" }.into(),
        url,
    })
}

#[cfg(target_os = "macos")]
fn set(service: Option<&str>, setting: &PlatformSetting) -> Result<()> {
    let service = service.ok_or_else(|| anyhow::anyhow!("choose a macOS network service"))?;
    command(
        "/usr/sbin/networksetup",
        &[
            "-setautoproxyurl",
            service,
            setting.url.as_deref().unwrap_or(""),
        ],
    )?;
    command(
        "/usr/sbin/networksetup",
        &["-setautoproxystate", service, &setting.mode],
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn current(_: Option<&str>) -> Result<PlatformSetting> {
    let schema = "org.gnome.system.proxy";
    let url = command("gsettings", &["get", schema, "autoconfig-url"])?;
    let url = url
        .strip_prefix('\'')
        .and_then(|url| url.strip_suffix('\''))
        .unwrap_or(&url)
        .to_owned();
    Ok(PlatformSetting {
        mode: command("gsettings", &["get", schema, "mode"])?,
        url: Some(url),
    })
}

#[cfg(target_os = "linux")]
fn set(_: Option<&str>, setting: &PlatformSetting) -> Result<()> {
    let schema = "org.gnome.system.proxy";
    command(
        "gsettings",
        &[
            "set",
            schema,
            "autoconfig-url",
            setting.url.as_deref().unwrap_or(""),
        ],
    )?;
    command("gsettings", &["set", schema, "mode", &setting.mode])?;
    Ok(())
}

#[cfg(target_os = "windows")]
const INTERNET_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[cfg(target_os = "windows")]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

#[cfg(target_os = "windows")]
fn current(_: Option<&str>) -> Result<PlatformSetting> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
    };

    let key = wide(INTERNET_SETTINGS);
    let name = wide("AutoConfigURL");
    let mut bytes = 0;
    let read = |buffer: *mut std::ffi::c_void, bytes: &mut u32| unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer,
            bytes,
        )
    };
    let status = read(std::ptr::null_mut(), &mut bytes);
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(PlatformSetting {
            mode: "on".into(),
            url: None,
        });
    }
    if status != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(status as i32).into());
    }
    ensure!(
        bytes <= 65_536 && bytes.is_multiple_of(2),
        "invalid PAC setting length"
    );
    let mut buffer = vec![0u16; (bytes / 2) as usize];
    let status = read(buffer.as_mut_ptr().cast(), &mut bytes);
    if status != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(status as i32).into());
    }
    let value = buffer.split(|unit| *unit == 0).next().unwrap_or_default();
    Ok(PlatformSetting {
        mode: "on".into(),
        url: Some(String::from_utf16(value)?),
    })
}

#[cfg(target_os = "windows")]
fn set(_: Option<&str>, setting: &PlatformSetting) -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        Networking::WinInet::{
            INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED, InternetSetOptionW,
        },
        System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW},
    };

    let key = wide(INTERNET_SETTINGS);
    let name = wide("AutoConfigURL");
    let status = match &setting.url {
        Some(url) => {
            let value = wide(url);
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    REG_SZ,
                    value.as_ptr().cast(),
                    (value.len() * 2) as u32,
                )
            }
        }
        None => unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) },
    };
    if status != ERROR_SUCCESS && !(setting.url.is_none() && status == ERROR_FILE_NOT_FOUND) {
        return Err(std::io::Error::from_raw_os_error(status as i32).into());
    }
    // Refresh WinINet in the interactive account without opening a helper console.
    unsafe {
        InternetSetOptionW(
            std::ptr::null(),
            INTERNET_OPTION_SETTINGS_CHANGED,
            std::ptr::null(),
            0,
        );
        InternetSetOptionW(
            std::ptr::null(),
            INTERNET_OPTION_REFRESH,
            std::ptr::null(),
            0,
        );
    }
    Ok(())
}

pub async fn serve(runtime: Arc<Runtime>, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:19082").await?;
    let router = Router::new().fallback(any(forward)).with_state(runtime);
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = shutdown.changed().await;
        })
        .await?;
    Ok(())
}

async fn forward(State(runtime): State<Arc<Runtime>>, mut request: Request) -> ApiResult<Response> {
    let proxy = available(&runtime)?;
    let allowed = proxy.config.lock().unwrap().authorities.clone();
    if request.uri().path() == "/proxy.pac" && request.uri().authority().is_none() {
        let hosts: std::collections::BTreeSet<_> = allowed
            .iter()
            .filter_map(|value| value.parse::<Authority>().ok())
            .map(|authority| authority.host().to_owned())
            .collect();
        let javascript = format!(
            "function FindProxyForURL(url, host) {{ var hosts = {}; return hosts.indexOf(host.toLowerCase()) >= 0 ? 'PROXY 127.0.0.1:19082' : 'DIRECT'; }}",
            serde_json::to_string(&hosts)?
        );
        return Ok((
            [
                ("content-type", "application/x-ns-proxy-autoconfig"),
                ("cache-control", "no-store"),
            ],
            javascript,
        )
            .into_response());
    }
    let connecting = request.method() == axum::http::Method::CONNECT;
    let authority = request.uri().authority().cloned().ok_or_else(|| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "destination authority required".into(),
        )
    })?;
    let host = authority.host().to_ascii_lowercase();
    let port = authority
        .port_u16()
        .unwrap_or(if connecting { 443 } else { 80 });
    let permitted = allowed
        .iter()
        .filter_map(|value| value.parse::<Authority>().ok())
        .any(|scope| {
            scope.host() == host
                && scope
                    .port_u16()
                    .map_or(matches!(port, 80 | 443), |value| value == port)
        });
    if !permitted {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "destination is outside the desktop proxy scope".into(),
        ));
    }
    let active = runtime.active.load_full();
    let mut record = flight(&active, None, request.method().as_str(), "/system-proxy");
    record.target = Some(format!("{host}:{port}"));
    record.decisions.push(Decision {
        stage: "desktop_proxy".into(),
        verdict: "allow".into(),
        reason: "destination selected in system integration".into(),
    });
    if connecting {
        let mut upstream = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::net::TcpStream::connect((host.as_str(), port)),
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::GATEWAY_TIMEOUT,
                "proxy destination timed out".into(),
            )
        })?
        .map_err(|_| {
            ApiError(
                StatusCode::BAD_GATEWAY,
                "proxy destination unavailable".into(),
            )
        })?;
        let upgrade = hyper::upgrade::on(&mut request);
        record.status = 200;
        runtime.record(&record);
        tokio::spawn(async move {
            if let Ok(downstream) = upgrade.await {
                let mut downstream = TokioIo::new(downstream);
                let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
            }
        });
        return Ok(StatusCode::OK.into_response());
    }
    ensure!(
        request.uri().scheme_str() == Some("http"),
        "HTTPS uses CONNECT"
    );
    let url = url::Url::parse(&request.uri().to_string()).map_err(anyhow::Error::from)?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "proxy destination must not contain credentials"
    );
    let (parts, body) = request.into_parts();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(anyhow::Error::from)?;
    let mut outgoing = client
        .request(parts.method, url)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()));
    for (name, value) in &parts.headers {
        if !crate::proxy::sensitive_or_hop(name.as_str())
            || name == "authorization"
            || name == "cookie"
        {
            outgoing = outgoing.header(name, value);
        }
    }
    let upstream = outgoing.send().await.map_err(|_| {
        ApiError(
            StatusCode::BAD_GATEWAY,
            "proxy destination unavailable".into(),
        )
    })?;
    record.status = upstream.status().as_u16();
    runtime.record(&record);
    let mut response = Response::builder().status(upstream.status());
    for (name, value) in upstream.headers() {
        if !crate::proxy::sensitive_or_hop(name.as_str()) || name == "set-cookie" {
            response = response.header(name, value);
        }
    }
    Ok(response
        .body(Body::from_stream(upstream.bytes_stream()))
        .map_err(anyhow::Error::from)?)
}
