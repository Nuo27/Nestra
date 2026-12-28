//! ChatGPT Business (Sign-in-with-ChatGPT) OAuth for the `openai-business`
//! endpoint kind. Nestra runs the SIWC token-sharing flow — the same one
//! opencode uses — NOT the legacy Codex client flow: the Codex client id
//! routes the browser through the API-platform gate (phone verification) on
//! accounts that never verified one, while SIWC is a pure ChatGPT-subscription
//! authorization with a dynamically-issued per-agent client id. The flow:
//!
//! 1. authorize at `{issuer}/api/accounts/authorize` with the registration
//!    client id; OpenAI issues (and registers) a per-agent client and returns
//!    it on the callback as an extra `client_id` parameter;
//! 2. exchange at `{issuer}/api/accounts/oauth/token`; the granted scope must
//!    include `chatgpt.tokens.use.direct`;
//! 3. traffic goes to `{resource}/responses` (`api.openai.com/v1`, standard
//!    Responses wire) with the bearer access token.
//!
//! Tokens are stored encrypted (`secrets.rs`, key `chatgpt-oauth-{endpoint_id}`),
//! never in the DB and never serialized to the UI. The issued `client_id` is
//! part of the stored blob — refresh requires it.
//!
//! Consumer: the gateway upstream (`credential_for` + the `chatgpt-account-id`
//! header, optional under SIWC). Usage windows are NOT available to this
//! sign-in — see `endpoint_quota`'s `OpenaiBusiness` arm.

use crate::error::{AppError, AppResult};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
/// Session revocation — called on sign-out so the refresh token stops being
/// live at OpenAI, not just locally.
const REVOKE_URL: &str = "https://auth.openai.com/api/accounts/oauth/revoke";
/// A logout must not hang on the network; the local credential is dropped
/// regardless of the outcome.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(5);
/// First-time sign-in uses this registration client; OpenAI issues and
/// registers a per-agent client and returns its id on the callback.
const REGISTRATION_CLIENT_ID: &str = "dynamic_agent_client";
/// The agent name OpenAI shows on the consent page (opencode sends its own).
const AGENT_NAME: &str = "Nestra";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// Subscription traffic target (standard Responses wire on api.openai.com).
const RESOURCE: &str = "https://api.openai.com/v1";
/// The granted scope that marks a successful token-sharing authorization.
const TOKEN_SHARING_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Callback server binds an EPHEMERAL port (SIWC registers the redirect per
/// authorization), so no fixed-port collision and no cross-flow pending state.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Refresh this many seconds before the reported access-token expiry so a
/// request landing right after the boundary never dials with a dead token.
const EXPIRY_SKEW_MS: i64 = 120_000;

/// The event fired when a login attempt finishes (success or failure). The
/// frontend listens while the login spinner is up.
pub const LOGIN_RESULT_EVENT: &str = "chatgpt-login-result";

/// Tokens + identity for one endpoint, persisted encrypted in `secrets.rs`.
/// NEVER serialized to the UI — `login_status` projects it. `client_id` is
/// the per-agent client OpenAI issued at sign-in; refresh fails without it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub client_id: String,
    /// ChatGPT account id claim (when the id_token carries it). Display only.
    #[serde(default)]
    pub account_id: Option<String>,
    /// ChatGPT plan claim from the id_token (`business`, `team`, `plus`, …).
    #[serde(default)]
    pub plan_type: Option<String>,
    /// Absolute expiry of `access_token` (ms since epoch).
    pub expires_at_ms: i64,
}

/// UI-facing projection of the login state — no token material.
#[derive(Debug, Clone, Serialize)]
pub struct LoginStatus {
    pub has_login: bool,
    pub account_id: Option<String>,
    pub plan_type: Option<String>,
    pub expires_at_ms: Option<i64>,
    pub token_expired: bool,
}

/// Payload of [`LOGIN_RESULT_EVENT`].
#[derive(Debug, Clone, Serialize)]
pub struct LoginResult {
    pub endpoint_id: String,
    pub ok: bool,
    pub error: Option<String>,
    pub plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    /// Seconds until the access token expires.
    #[serde(default)]
    expires_in: Option<i64>,
}

fn secret_id(endpoint_id: &str) -> String {
    format!("chatgpt-oauth-{endpoint_id}")
}

fn load_creds(endpoint_id: &str) -> AppResult<Option<StoredTokens>> {
    let Some(json) = crate::secrets::get(&secret_id(endpoint_id))? else {
        return Ok(None);
    };
    serde_json::from_str::<StoredTokens>(&json)
        .map(Some)
        .map_err(|e| AppError::Internal(format!("corrupt ChatGPT login blob: {e}")))
}

fn store_creds(endpoint_id: &str, tokens: &StoredTokens) -> AppResult<()> {
    let json = serde_json::to_string(tokens)
        .map_err(|e| AppError::Internal(format!("serialize login blob: {e}")))?;
    crate::secrets::set(&secret_id(endpoint_id), &json)
}

pub fn has_login(endpoint_id: &str) -> bool {
    matches!(load_creds(endpoint_id), Ok(Some(_)))
}

/// True when the access token is at/inside the refresh skew window. Pure so
/// tests can pin the boundary behaviour.
fn is_expired(tokens: &StoredTokens, now_ms: i64) -> bool {
    now_ms >= tokens.expires_at_ms - EXPIRY_SKEW_MS
}

pub fn login_status(endpoint_id: &str) -> AppResult<LoginStatus> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    Ok(match load_creds(endpoint_id)? {
        Some(t) => LoginStatus {
            has_login: true,
            token_expired: is_expired(&t, now_ms),
            account_id: t.account_id,
            plan_type: t.plan_type,
            expires_at_ms: Some(t.expires_at_ms),
        },
        None => LoginStatus {
            has_login: false,
            account_id: None,
            plan_type: None,
            expires_at_ms: None,
            token_expired: false,
        },
    })
}

/// Drop the login for an endpoint: revoke the refresh token at OpenAI, then
/// delete the stored blob and its cache entry. A failed revoke (offline,
/// token already gone) is logged and the local logout proceeds.
pub fn logout(endpoint_id: &str) -> AppResult<()> {
    // A corrupt blob can't be revoked either — still falls through to the
    // local delete below.
    let stored = load_creds(endpoint_id).ok().flatten();
    forget_login(endpoint_id, stored.as_ref(), REVOKE_URL)
}

/// The half of [`logout`] that needs nothing from the keychain: revoke the
/// tokens already in hand (best-effort), then drop the local blob and its
/// cache entry. `revoke_url` is a parameter so the sequence is testable on a
/// local listener, without any stored credential.
fn forget_login(
    endpoint_id: &str,
    stored: Option<&StoredTokens>,
    revoke_url: &str,
) -> AppResult<()> {
    if let Some(tokens) = stored {
        if !tokens.client_id.is_empty() && !tokens.refresh_token.is_empty() {
            if let Err(e) =
                revoke_refresh_token(revoke_url, &tokens.client_id, &tokens.refresh_token)
            {
                tracing::warn!(
                    endpoint = %endpoint_id, error = %e,
                    "chatgpt token revoke failed — dropping the local login anyway"
                );
            }
        }
    }
    crate::secrets::delete(&secret_id(endpoint_id))?;
    if let Ok(mut cache) = TOKEN_CACHE.lock() {
        cache.remove(endpoint_id);
    }
    Ok(())
}

/// Ask OpenAI to end the session (RFC 7009 shape: the refresh token with a
/// `refresh_token` hint and the client it was issued to). Tokens that are
/// already invalid answer 2xx as well, so any success status is done.
fn revoke_refresh_token(url: &str, client_id: &str, refresh_token: &str) -> AppResult<()> {
    ureq::post(url)
        .timeout(REVOKE_TIMEOUT)
        .send_form(&[
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ])
        .map_err(|e| AppError::Internal(format!("revoke endpoint: {e}")))?;
    Ok(())
}

// ---- PKCE + id_token claims ----

/// `(code_verifier, S256 code_challenge)` per RFC 7636. The verifier is 64
/// base64url chars; the challenge is the SHA-256 of the verifier, unpadded.
fn pkce_pair() -> (String, String) {
    let mut bytes = [0u8; 48];
    rand::thread_rng().fill_bytes(&mut bytes);
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    (verifier, URL_SAFE_NO_PAD.encode(digest))
}

fn random_state() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Claims we display from the id_token — all optional under SIWC (the issued
/// client determines which org/account claims are embedded). Returns
/// `(account_id, plan_type)`.
fn parse_id_token_claims(id_token: &str) -> Option<(Option<String>, Option<String>)> {
    let payload = id_token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let auth = v.get("https://api.openai.com/auth")?;
    let account = auth
        .get("chatgpt_account_id")
        .and_then(|a| a.as_str())
        .map(String::from);
    let plan = auth
        .get("chatgpt_plan_type")
        .and_then(|p| p.as_str())
        .map(String::from);
    Some((account, plan))
}

/// Fold a token-endpoint response into the stored blob. A response without
/// `refresh_token` keeps the previous one (rotation is optional); claims
/// re-read from a fresh `id_token` when present. `client_id` is unchanged —
/// it comes from the callback, not the token response.
fn merge_token_response(prev: &StoredTokens, resp: &TokenResponse) -> StoredTokens {
    let expires_at_ms =
        chrono::Utc::now().timestamp_millis() + resp.expires_in.unwrap_or(3600) * 1000;
    let (account_id, plan_type) = match &resp.id_token {
        Some(id_token) => parse_id_token_claims(id_token).unwrap_or_else(|| {
            (prev.account_id.clone(), prev.plan_type.clone())
        }),
        None => (prev.account_id.clone(), prev.plan_type.clone()),
    };
    StoredTokens {
        access_token: resp.access_token.clone(),
        refresh_token: resp
            .refresh_token
            .clone()
            .unwrap_or_else(|| prev.refresh_token.clone()),
        client_id: prev.client_id.clone(),
        account_id,
        plan_type,
        expires_at_ms,
    }
}

/// The authorize URL — byte-for-byte the shape opencode sends for SIWC
/// (`/api/accounts/authorize`, registration client, token-sharing scope,
/// `resource` binding). The legacy Codex client flow is deliberately NOT
/// used: it routes the browser through the API-platform gate (phone
/// verification) on unverified accounts.
fn authorize_url(redirect: &str, challenge: &str, state: &str, nonce: &str, host_id: &str) -> String {
    use url::form_urlencoded;
    let mut q = form_urlencoded::Serializer::new(String::new());
    q.append_pair("client_id", REGISTRATION_CLIENT_ID);
    q.append_pair("agent_name_hint", AGENT_NAME);
    q.append_pair("ext_agent_host_id", host_id);
    q.append_pair("response_type", "code");
    q.append_pair("redirect_uri", redirect);
    q.append_pair("scope", SCOPES);
    q.append_pair("resource", RESOURCE);
    q.append_pair("state", state);
    q.append_pair("nonce", nonce);
    q.append_pair("code_challenge_method", "S256");
    q.append_pair("code_challenge", challenge);
    format!("{AUTHORIZE_URL}?{}", q.finish())
}

/// Stable per-install agent host id (`ext_agent_host_id` on authorize) —
/// OpenAI pins an issued client to the host it was created from, so this
/// MUST be the same uuid on every login. Persisted in `setting_kv`.
fn load_or_create_host_id(conn: &rusqlite::Connection) -> AppResult<String> {
    const KEY: &str = "chatgpt.host_id";
    if let Some(v) = crate::db::get_setting(conn, KEY).ok().flatten() {
        if let Some(s) = v.as_str() {
            if !s.is_empty() {
                return Ok(s.to_string());
            }
        }
    }
    let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    crate::db::set_setting(conn, KEY, &serde_json::json!(id))?;
    Ok(id)
}

// ---- token endpoint ----

const HTTP_TIMEOUT: u64 = 20;

fn token_request(form: &[(&str, &str)]) -> AppResult<TokenResponse> {
    let resp = ureq::post(TOKEN_URL)
        .timeout(Duration::from_secs(HTTP_TIMEOUT))
        .send_form(form)
        .map_err(|e| AppError::Internal(format!("token endpoint: {e}")))?;
    resp.into_json::<TokenResponse>()
        .map_err(|e| AppError::Internal(format!("token endpoint response: {e}")))
}

fn exchange_code(
    code: &str,
    client_id: &str,
    redirect: &str,
    verifier: &str,
) -> AppResult<TokenResponse> {
    token_request(&[
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect),
        ("resource", RESOURCE),
    ])
}

fn refresh_tokens(client_id: &str, refresh_token: &str) -> AppResult<TokenResponse> {
    token_request(&[
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
        ("resource", RESOURCE),
    ])
}

// ---- in-memory cache + single-flight refresh ----

static TOKEN_CACHE: LazyLock<Mutex<HashMap<String, StoredTokens>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// One refresh at a time per endpoint: concurrent requests hitting an
/// expired token must not stampede the token endpoint (refresh tokens are
/// single-use-ish under rotation — a stampede can burn them).
static REFRESH_GUARDS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn refresh_guard(endpoint_id: &str) -> Arc<Mutex<()>> {
    let mut guards = REFRESH_GUARDS.lock().unwrap_or_else(|e| e.into_inner());
    guards
        .entry(endpoint_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Cache the tokens for the hot path (gateway dials hit this per request;
/// `secrets.rs` is a file read we only pay when the cache is cold).
fn cache_put(endpoint_id: &str, tokens: &StoredTokens) {
    if let Ok(mut cache) = TOKEN_CACHE.lock() {
        cache.insert(endpoint_id.to_string(), tokens.clone());
    }
}

fn cache_get(endpoint_id: &str) -> Option<StoredTokens> {
    TOKEN_CACHE
        .lock()
        .ok()
        .and_then(|c| c.get(endpoint_id).cloned())
}

/// Ensure-fresh entry point: returns a cached token if valid, else holds the
/// endpoint's refresh guard, re-reads the stored blob (another waiter may
/// have refreshed while we queued), and rotates it.
///
/// Blocking network call in the dial path — same posture as the existing
/// `secrets::get` there; the refresh is a small token-endpoint POST and is
/// amortized by the cache.
fn ensure_fresh(endpoint_id: &str) -> AppResult<StoredTokens> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Some(t) = cache_get(endpoint_id) {
        if !is_expired(&t, now_ms) {
            return Ok(t);
        }
    }
    let _guard = refresh_guard(endpoint_id);
    // Double-check after acquiring the guard: the queue leader may have
    // already refreshed for us.
    let stored = if let Some(t) = cache_get(endpoint_id) {
        if !is_expired(&t, now_ms) {
            return Ok(t);
        }
        t
    } else {
        load_creds(endpoint_id)?.ok_or_else(|| {
            AppError::Validation("ChatGPT login not completed — sign in on the provider page".into())
        })?
    };
    if !is_expired(&stored, now_ms) {
        cache_put(endpoint_id, &stored);
        return Ok(stored);
    }
    let refreshed =
        merge_token_response(&stored, &refresh_tokens(&stored.client_id, &stored.refresh_token)?);
    store_creds(endpoint_id, &refreshed)?;
    cache_put(endpoint_id, &refreshed);
    Ok(refreshed)
}

/// Gateway dial path: the access token for a login-based endpoint, `None`
/// when the endpoint has no ChatGPT login (callers fall back to the plain
/// API key). A refresh failure surfaces as a credential-read error → the
/// forward classifies it Unreachable → the normal failover ladder applies.
pub fn credential_for(endpoint_id: &str) -> AppResult<Option<String>> {
    if !has_login(endpoint_id) {
        return crate::secrets::get(endpoint_id);
    }
    Ok(Some(ensure_fresh(endpoint_id)?.access_token))
}

/// The `chatgpt-account-id` header value for a login-based endpoint (`None`
/// otherwise). Under SIWC the issued client is already bound to one account,
/// so this is display metadata — the header is a no-op when absent.
pub fn account_id_for(endpoint_id: &str) -> Option<String> {
    if let Some(t) = cache_get(endpoint_id) {
        return t.account_id;
    }
    load_creds(endpoint_id).ok().flatten().and_then(|t| t.account_id)
}

// ---- login flow ----

/// Start a login: bind an EPHEMERAL callback port (SIWC registers the
/// redirect per authorization — no fixed port, no pending-login contention),
/// build the authorize URL, and hand it back for the frontend to open. The
/// listener runs on the async runtime; when the browser round-trips, the
/// code is exchanged (with the client id OpenAI issued ON the callback),
/// tokens stored, and [`LOGIN_RESULT_EVENT`] emitted. `db` is the app's
/// write connection — the fresh login clears the quota plan's provisioned
/// gate so the first fetch re-verifies.
pub async fn login_start(
    endpoint_id: String,
    app: AppHandle,
    db: Arc<Mutex<rusqlite::Connection>>,
) -> AppResult<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| AppError::Internal(format!("callback bind failed: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| AppError::Internal(format!("callback port: {e}")))?
        .port();
    let redirect = format!("http://127.0.0.1:{port}/auth/callback");
    let (verifier, challenge) = pkce_pair();
    let state = random_state();
    let nonce = random_state();
    let host_id = {
        let conn = db.lock().map_err(|e| AppError::Internal(e.to_string()))?;
        load_or_create_host_id(&conn)?
    };
    let url = authorize_url(&redirect, &challenge, &state, &nonce, &host_id);

    let app_for_task = app.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = run_login(&endpoint_id, listener, &redirect, &verifier, &state, &db).await;
        match &outcome {
            Ok(_) => tracing::info!(endpoint = %endpoint_id, "chatgpt login completed"),
            Err(e) => tracing::warn!(endpoint = %endpoint_id, error = %e, "chatgpt login failed"),
        }
        let payload = match &outcome {
            Ok(plan) => LoginResult {
                endpoint_id: endpoint_id.clone(),
                ok: true,
                error: None,
                plan_type: plan.clone(),
            },
            Err(e) => LoginResult {
                endpoint_id: endpoint_id.clone(),
                ok: false,
                error: Some(e.to_string()),
                plan_type: None,
            },
        };
        let _ = app_for_task.emit(LOGIN_RESULT_EVENT, &payload);
    });
    Ok(url)
}

/// Await the browser callback (single exchange; any non-callback request is
/// answered and ignored), then run the blocking token exchange off the async
/// runtime. Returns the plan type on success (`None` when the token carries
/// no plan claim — the login itself is still good).
async fn run_login(
    endpoint_id: &str,
    listener: tokio::net::TcpListener,
    redirect: &str,
    verifier: &str,
    state: &str,
    db: &Arc<Mutex<rusqlite::Connection>>,
) -> AppResult<Option<String>> {
    let (code, client_id) = match
        tokio::time::timeout(CALLBACK_TIMEOUT, await_callback(listener, state)).await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(AppError::Validation(
                "login timed out — no callback within 5 minutes".into(),
            ))
        }
    };
    // Blocking token exchange off the async runtime.
    let endpoint = endpoint_id.to_string();
    let redirect = redirect.to_string();
    let verifier = verifier.to_string();
    let db = db.clone();
    let plan = tauri::async_runtime::spawn_blocking(move || {
        finish_login(&endpoint, &code, &client_id, &redirect, &verifier, &db)
    })
    .await
    .map_err(|e| AppError::Internal(format!("login task join: {e}")))??;
    Ok(plan)
}

/// One loopback exchange: accept until the real callback arrives, parse
/// `code` + `state` + the ISSUED `client_id`, answer the browser. State
/// mismatch = CSRF attempt → refused, listener keeps waiting.
async fn await_callback(
    listener: tokio::net::TcpListener,
    state: &str,
) -> AppResult<(String, String)> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|e| AppError::Internal(format!("callback accept: {e}")))?;
        // Read until the end of the request head; a browser redirect is
        // small, so a fixed cap is plenty (and bounds a hostile client).
        let mut buf = vec![0u8; 16 * 1024];
        let mut head = Vec::new();
        loop {
            let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                .await
                .map_err(|e| AppError::Internal(format!("callback read: {e}")))?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
            if head.windows(4).any(|w| w == b"\r\n\r\n") || head.len() >= buf.len() {
                break;
            }
        }
        let head = String::from_utf8_lossy(&head);
        let Some(target) = head.split_whitespace().nth(1) else {
            continue;
        };
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != "/auth/callback" {
            respond(&mut stream, 404, "not found").await;
            continue;
        }
        let mut code = None;
        let mut got_state = None;
        let mut client_id = None;
        let mut error = None;
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => got_state = Some(v.into_owned()),
                "client_id" => client_id = Some(v.into_owned()),
                "error" => error = Some(v.into_owned()),
                _ => {}
            }
        }
        if got_state.as_deref() != Some(state) {
            respond(&mut stream, 400, "state mismatch").await;
            continue;
        }
        if let Some(err) = error {
            let msg = format!("authorization failed: {err}");
            respond(&mut stream, 200, "登录失败，请关闭此页面并重试 / Login failed, you can close this tab").await;
            return Err(AppError::Validation(msg));
        }
        let (Some(code), Some(client_id)) = (code, client_id) else {
            respond(&mut stream, 400, "missing code or client id").await;
            continue;
        };
        tracing::info!("chatgpt login callback received");
        respond(&mut stream, 200, "授权完成，请关闭此页面 / Authorized, you can close this tab").await;
        return Ok((code, client_id));
    }
}

async fn respond(stream: &mut tokio::net::TcpStream, status: u16, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><body style=\"font-family:system-ui;display:grid;place-items:center;height:100vh;margin:0\"><p>{text}</p></body>"
    );
    let head = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    use tokio::io::AsyncWriteExt;
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Exchange the callback code (with the issued client id), persist the
/// tokens, prime the cache, and clear the quota plan's provisioned gate (a
/// new login is a creds change — the first fetch re-verifies, mirroring the
/// OpenCode creds editor). Returns the plan type for the event payload.
fn finish_login(
    endpoint_id: &str,
    code: &str,
    client_id: &str,
    redirect: &str,
    verifier: &str,
    db: &Arc<Mutex<rusqlite::Connection>>,
) -> AppResult<Option<String>> {
    let resp = exchange_code(code, client_id, redirect, verifier)?;
    let granted = resp.scope.as_deref().unwrap_or_default();
    if !granted.split(' ').any(|s| s == TOKEN_SHARING_SCOPE) {
        return Err(AppError::Internal(format!(
            "sign-in finished without token sharing (scope: '{}') — sign in again and allow token sharing",
            granted
        )));
    }
    let (account_id, plan_type) = match &resp.id_token {
        Some(id_token) => parse_id_token_claims(id_token).unwrap_or((None, None)),
        None => (None, None),
    };
    let expires_at_ms =
        chrono::Utc::now().timestamp_millis() + resp.expires_in.unwrap_or(3600) * 1000;
    let tokens = StoredTokens {
        access_token: resp.access_token,
        refresh_token: resp.refresh_token.unwrap_or_default(),
        client_id: client_id.to_string(),
        account_id,
        plan_type: plan_type.clone(),
        expires_at_ms,
    };
    store_creds(endpoint_id, &tokens)?;
    cache_put(endpoint_id, &tokens);
    let conn = db.lock().map_err(|e| AppError::Internal(e.to_string()))?;
    let _ = crate::quota_refresh::update_settings(&conn, |settings| {
        let entry = settings.endpoints.entry(endpoint_id.to_string()).or_default();
        entry.provisioned = Some(false);
    });
    Ok(plan_type)
}

#[cfg(test)]
mod tests;
