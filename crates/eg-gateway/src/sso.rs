use crate::*;
use axum::{Json, extract::Query, http::HeaderValue, response::Redirect, routing::post};
use openidconnect::{
    AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken, IssuerUrl, Nonce,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, TokenResponse,
    core::{CoreClient, CoreProviderMetadata, CoreResponseType},
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    callback: String,
    #[serde(default)]
    operators: BTreeSet<String>,
    #[serde(default)]
    viewers: BTreeSet<String>,
    ca_file: Option<PathBuf>,
}

struct Pending {
    browser: String,
    nonce: Nonce,
    verifier: PkceCodeVerifier,
    expires: i64,
}

#[derive(Clone)]
pub struct Session {
    pub subject: String,
    pub operator: bool,
    expires: i64,
}

pub struct Sso {
    settings: Settings,
    metadata: CoreProviderMetadata,
    client: reqwest::Client,
    callback: url::Url,
    pending: Mutex<BTreeMap<String, Pending>>,
    sessions: Mutex<BTreeMap<String, Session>>,
}

impl Sso {
    pub async fn load(path: &std::path::Path) -> Result<Self> {
        let settings: Settings = serde_yaml::from_slice(&tokio::fs::read(path).await?)?;
        let issuer = url::Url::parse(&settings.issuer)?;
        let callback = url::Url::parse(&settings.callback)?;
        ensure!(
            issuer.scheme() == "https"
                && issuer.host().is_some()
                && issuer.username().is_empty()
                && issuer.password().is_none()
                && issuer.query().is_none()
                && issuer.fragment().is_none(),
            "OIDC issuer must be an HTTPS URL"
        );
        ensure!(
            callback.host().is_some()
                && callback.username().is_empty()
                && callback.password().is_none()
                && callback.path() == "/auth/callback"
                && callback.query().is_none()
                && callback.fragment().is_none()
                && (callback.scheme() == "https"
                    || (callback.scheme() == "http"
                        && matches!(callback.host_str(), Some("127.0.0.1" | "localhost")))),
            "OIDC callback must be an HTTPS /auth/callback or an HTTP loopback callback"
        );
        ensure!(
            !settings.client_id.trim().is_empty() && !settings.operators.is_empty(),
            "configure an OIDC client ID and operator subjects"
        );
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12));
        if let Some(path) = &settings.ca_file {
            builder = builder.add_root_certificate(reqwest::Certificate::from_pem(
                &tokio::fs::read(path).await?,
            )?);
        }
        let client = builder.build()?;
        let metadata =
            CoreProviderMetadata::discover_async(IssuerUrl::new(settings.issuer.clone())?, &client)
                .await?;
        ensure!(
            metadata.authorization_endpoint().url().scheme() == "https"
                && metadata
                    .token_endpoint()
                    .is_some_and(|endpoint| endpoint.url().scheme() == "https")
                && metadata.jwks_uri().url().scheme() == "https",
            "OIDC discovery endpoints must use HTTPS"
        );
        Ok(Self {
            settings,
            metadata,
            client,
            callback,
            pending: Mutex::new(BTreeMap::new()),
            sessions: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn session(&self, headers: &HeaderMap) -> Option<Session> {
        let token = cookie(headers, "eg_session")?;
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&eg_storage::token_hash(token))
            .cloned()?;
        (session.expires > now_ms()).then_some(session)
    }

    pub fn same_origin(&self, headers: &HeaderMap) -> bool {
        headers
            .get("origin")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|origin| origin == self.callback.origin().ascii_serialization())
    }

    fn attributes(&self) -> &str {
        if self.callback.scheme() == "https" {
            "Path=/; HttpOnly; SameSite=Lax; Secure"
        } else {
            "Path=/; HttpOnly; SameSite=Lax"
        }
    }
}

pub fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/auth/status", get(status))
        .route("/auth/start", get(start))
        .route("/auth/callback", get(callback))
        .route("/auth/logout", post(logout))
}

fn configured(runtime: &Runtime) -> ApiResult<&Sso> {
    runtime
        .sso
        .get()
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "SSO is not configured".into()))
}

async fn status(State(runtime): State<Arc<Runtime>>, headers: HeaderMap) -> Json<Value> {
    let sso = runtime.sso.get();
    let session = sso.and_then(|sso| sso.session(&headers));
    Json(
        json!({"available":sso.is_some(),"session":session.map(|session|json!({"subject":session.subject,"operator":session.operator}))}),
    )
}

fn random() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all("cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name).then_some(value)
        })
}

macro_rules! client {
    ($sso:expr) => {
        CoreClient::from_provider_metadata(
            $sso.metadata.clone(),
            ClientId::new($sso.settings.client_id.clone()),
            $sso.settings
                .client_secret
                .as_ref()
                .map(|reference| secret(reference))
                .transpose()?
                .map(ClientSecret::new),
        )
        .set_redirect_uri(RedirectUrl::new($sso.callback.to_string()).map_err(anyhow::Error::from)?)
    };
}

async fn start(State(runtime): State<Arc<Runtime>>) -> ApiResult<Response> {
    let sso = configured(&runtime)?;
    let client = client!(sso);
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state, nonce) = client
        .authorize_url(
            AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .set_pkce_challenge(challenge)
        .url();
    let mut pending = sso.pending.lock().unwrap();
    pending.retain(|_, item| item.expires > now_ms());
    ensure!(pending.len() < 1024, "too many pending sign-ins");
    let browser = random();
    pending.insert(
        state.secret().clone(),
        Pending {
            browser: eg_storage::token_hash(&browser),
            nonce,
            verifier,
            expires: now_ms() + 300_000,
        },
    );
    let mut response = Redirect::to(url.as_str()).into_response();
    response.headers_mut().insert(
        "set-cookie",
        HeaderValue::from_str(&format!(
            "eg_login={browser}; {}; Max-Age=300",
            sso.attributes()
        ))
        .map_err(anyhow::Error::from)?,
    );
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    Ok(response)
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: String,
}

async fn callback(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> ApiResult<Response> {
    let sso = configured(&runtime)?;
    let browser = eg_storage::token_hash(cookie(&headers, "eg_login").unwrap_or_default());
    let pending = {
        let mut pending = sso.pending.lock().unwrap();
        ensure!(
            pending
                .get(&query.state)
                .is_some_and(|login| login.expires > now_ms()
                    && bool::from(login.browser.as_bytes().ct_eq(browser.as_bytes()))),
            "sign-in is expired or belongs to another browser"
        );
        pending.remove(&query.state).unwrap()
    };
    let client = client!(sso);
    let response = client
        .exchange_code(AuthorizationCode::new(query.code))
        .map_err(anyhow::Error::from)?
        .set_pkce_verifier(pending.verifier)
        .request_async(&sso.client)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::UNAUTHORIZED,
                "OIDC token exchange failed".into(),
            )
        })?;
    let token = response.id_token().ok_or_else(|| {
        ApiError(
            StatusCode::UNAUTHORIZED,
            "provider returned no ID token".into(),
        )
    })?;
    let claims = token
        .claims(&client.id_token_verifier(), &pending.nonce)
        .map_err(|_| {
            ApiError(
                StatusCode::UNAUTHORIZED,
                "OIDC ID token validation failed".into(),
            )
        })?;
    let subject = claims.subject().as_str().to_owned();
    let operator = sso.settings.operators.contains(&subject);
    if !operator && !sso.settings.viewers.contains(&subject) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "company identity has no gateway role".into(),
        ));
    }
    let expires = (claims.expiration().timestamp_millis()).min(now_ms() + 3_600_000);
    let ticket = random();
    let mut sessions = sso.sessions.lock().unwrap();
    sessions.retain(|_, session| session.expires > now_ms());
    ensure!(sessions.len() < 1024, "too many active sign-ins");
    sessions.insert(
        eg_storage::token_hash(&ticket),
        Session {
            subject,
            operator,
            expires,
        },
    );
    let mut response = Redirect::to("/").into_response();
    for cookie in [
        format!(
            "eg_session={ticket}; {}; Max-Age={}",
            sso.attributes(),
            (expires - now_ms()).max(0) / 1_000
        ),
        format!("eg_login=; {}; Max-Age=0", sso.attributes()),
    ] {
        response.headers_mut().append(
            "set-cookie",
            HeaderValue::from_str(&cookie).map_err(anyhow::Error::from)?,
        );
    }
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn logout(State(runtime): State<Arc<Runtime>>, headers: HeaderMap) -> ApiResult<Response> {
    let sso = configured(&runtime)?;
    ensure!(
        sso.same_origin(&headers),
        "sign-out origin does not match the configured gateway origin"
    );
    if let Some(ticket) = cookie(&headers, "eg_session") {
        sso.sessions
            .lock()
            .unwrap()
            .remove(&eg_storage::token_hash(ticket));
    }
    let cookie = HeaderValue::from_str(&format!("eg_session=; {}; Max-Age=0", sso.attributes()))
        .map_err(anyhow::Error::from)?;
    Ok(([("set-cookie", cookie)], Json(json!({"signed_out":true}))).into_response())
}
