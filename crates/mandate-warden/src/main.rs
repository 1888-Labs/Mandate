//! Mandate Warden: the only way an agent reaches the outside world.
//!
//! Runs on its own Fly.io Sprite, the only Sprite allowed to use the
//! connectors. Every call an agent makes arrives signed by the agent's key;
//! the Warden checks it against the agent's mandates and forwards it
//! through the connector only if it is allowed.

mod auth;
mod github;
mod ollama;
mod sprites;
mod state;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use mandate_core::{AuthorizationDecision, AuthorizationRequest, DenyReason, Mandate};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::auth::ReplayGuard;
use crate::sprites::Sprites;
use crate::state::{DecisionRecord, GrantRequest, WardenState};

/// A connector the Warden fronts.
#[derive(Clone, Copy)]
enum Provider {
    Github,
    Ollama,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Provider::Github => "github",
            Provider::Ollama => "ollama",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Provider::Github => "/v1/gateway/github/",
            Provider::Ollama => "/v1/gateway/ollama/",
        }
    }

    fn classify(self, method: &str, path: &str, body: &Value) -> github::Operation {
        match self {
            Provider::Github => github::classify(method, path, body),
            Provider::Ollama => ollama::classify(method, path, body),
        }
    }

    /// Where this provider's calls go: its Sprites connector when one is
    /// configured, otherwise the provider's API with a Warden-held key.
    fn route(self, config: &Config) -> Option<Route> {
        let (connection, direct) = match self {
            Provider::Github => (&config.github_connection, &config.github_direct),
            Provider::Ollama => (&config.ollama_connection, &config.ollama_direct),
        };
        match (connection, direct) {
            (Some(id), _) => Some(Route::Connector(id.clone())),
            (None, Some(d)) => Some(Route::Direct(d.clone())),
            (None, None) => None,
        }
    }
}

#[derive(Clone)]
struct Direct {
    base: String,
    token: Option<String>,
}

enum Route {
    Connector(String),
    Direct(Direct),
}

struct Config {
    github_connection: Option<String>,
    ollama_connection: Option<String>,
    github_direct: Option<Direct>,
    ollama_direct: Option<Direct>,
    admin_token: Option<String>,
    agent_sprite: String,
    checkpoint_on_write: bool,
    restore_on_deny: bool,
}

struct App {
    config: Config,
    state: Mutex<WardenState>,
    replay: Mutex<ReplayGuard>,
    sprites: Sprites,
    /// Last network-policy read, so a busy dashboard doesn't hammer the API.
    proof_cache: Mutex<Option<(std::time::Instant, Value)>>,
}

type Shared = Arc<App>;

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn flag(key: &str) -> bool {
    env(key).is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let data = PathBuf::from(env("WARDEN_DATA").unwrap_or_else(|| "warden-data".into()));
    let state = WardenState::open(data).expect("open warden state");
    let config = Config {
        github_connection: env("GITHUB_CONNECTION_ID"),
        ollama_connection: env("OLLAMA_CONNECTION_ID"),
        github_direct: env("GITHUB_TOKEN").map(|token| Direct {
            base: env("GITHUB_API_URL").unwrap_or_else(|| "https://api.github.com".into()),
            token: Some(token),
        }),
        ollama_direct: env("OLLAMA_URL").map(|base| Direct {
            base,
            token: env("OLLAMA_API_KEY"),
        }),
        admin_token: env("WARDEN_ADMIN_TOKEN"),
        agent_sprite: env("AGENT_SPRITE").unwrap_or_else(|| "mandate-agent".into()),
        checkpoint_on_write: flag("WARDEN_CHECKPOINT_ON_WRITE"),
        restore_on_deny: flag("WARDEN_RESTORE_ON_DENY"),
    };
    let sprites = Sprites::new(
        env("SPRITES_GATEWAY").unwrap_or_else(|| "https://api.sprites.dev/v1/gateway".into()),
        env("SPRITES_API").unwrap_or_else(|| "https://api.sprites.dev".into()),
        env("SPRITES_TOKEN"),
    );
    let mode = |p: Provider| match p.route(&config) {
        Some(Route::Connector(_)) => "sprites-connector",
        Some(Route::Direct(_)) => "direct",
        None => "off",
    };
    info!(
        owner = %state.owner(),
        admin = config.admin_token.is_some(),
        manage = sprites.can_manage(),
        github = mode(Provider::Github),
        ollama = mode(Provider::Ollama),
        "warden starting"
    );

    let app = Arc::new(App {
        config,
        state: Mutex::new(state),
        replay: Mutex::new(ReplayGuard::default()),
        proof_cache: Mutex::new(None),
        sprites,
    });
    let router = Router::new()
        .route("/", get(home))
        .route("/health", get(|| async { "ok" }))
        .route("/v1/state", get(snapshot))
        .route("/v1/proof", get(proof))
        .route("/v1/mandates", post(submit_mandate))
        .route("/v1/admin/mandates", post(grant))
        .route("/v1/admin/revoke", post(revoke))
        .route("/v1/admin/agent/checkpoint", post(checkpoint_agent))
        .route("/v1/admin/agent/restore", post(restore_agent))
        .route("/v1/gateway/github/{*path}", any(github))
        .route("/v1/gateway/ollama/{*path}", any(ollama))
        .layer(axum::middleware::from_fn(security_headers))
        // Public state may be read from anywhere; nothing else cross-origin.
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods([axum::http::Method::GET]),
        )
        .with_state(app);

    let port = env("PORT").unwrap_or_else(|| "8080".into());
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("bind");
    info!("listening on :{port}");
    axum::serve(listener, router).await.expect("serve");
}

/// Headers on every response. The dashboard holds the admin token, so it
/// must not be framed (clickjacking a Revoke or Restore click).
async fn security_headers(request: Request, next: axum::middleware::Next) -> Response {
    let is_page = request.uri().path() == "/";
    let mut res = next.run(request).await;
    let h = res.headers_mut();
    let set = |h: &mut HeaderMap, k: &'static str, v: &'static str| {
        h.insert(k, axum::http::HeaderValue::from_static(v));
    };
    set(h, "x-content-type-options", "nosniff");
    set(h, "x-frame-options", "DENY");
    set(h, "referrer-policy", "no-referrer");
    if is_page {
        set(
            h,
            "content-security-policy",
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline' https://fonts.googleapis.com; \
             font-src https://fonts.gstatic.com; img-src data:; connect-src 'self'; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        );
    } else {
        set(
            h,
            "content-security-policy",
            "default-src 'none'; frame-ancestors 'none'",
        );
    }
    res
}

/// The live dashboard: a single self-contained page that polls `/v1/state`.
async fn home() -> Html<&'static str> {
    Html(include_str!("dashboard.html"))
}

async fn snapshot(State(app): State<Shared>) -> Json<Value> {
    Json(app.state.lock().await.snapshot())
}

/// What the agent can reach and where credentials live, read live from
/// Fly.io where possible, so the dashboard can show it rather than claim it.
async fn proof(State(app): State<Shared>) -> Json<Value> {
    const TTL: std::time::Duration = std::time::Duration::from_secs(60);
    if let Some((at, cached)) = app.proof_cache.lock().await.as_ref() {
        if at.elapsed() < TTL {
            return Json(cached.clone());
        }
    }
    let sprite = app.config.agent_sprite.clone();
    let network = if app.sprites.can_manage() {
        match app.sprites.network_policy(&sprite).await {
            Ok(v) => {
                json!({ "source": "sprites-api", "rules": v.get("rules").cloned().unwrap_or(Value::Null) })
            }
            Err(e) => {
                warn!(error = %e, "network policy read failed");
                json!({ "source": "sprites-api", "error": "unavailable" })
            }
        }
    } else {
        json!({ "source": "none" })
    };
    let via = |connector: bool, direct: bool| {
        if connector {
            "connector"
        } else if direct {
            "warden"
        } else {
            "none"
        }
    };
    let out = json!({
        "agentSprite": sprite,
        "network": network,
        "github": via(app.config.github_connection.is_some(), app.config.github_direct.is_some()),
        "ollama": via(app.config.ollama_connection.is_some(), app.config.ollama_direct.is_some()),
        "checkpointOnWrite": app.config.checkpoint_on_write,
        "restoreOnDeny": app.config.restore_on_deny,
        "checkedAt": now(),
    });
    *app.proof_cache.lock().await = Some((std::time::Instant::now(), out.clone()));
    Json(out)
}

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": code, "message": message.into() })),
    )
        .into_response()
}

// The error is a ready-to-send response; boxing it buys nothing here.
#[allow(clippy::result_large_err)]
async fn require_admin(
    app: &App,
    headers: &HeaderMap,
    method: &str,
    path_and_query: &str,
    body: &[u8],
) -> Result<(), Response> {
    let signed = headers.contains_key("x-mandate-admin-timestamp")
        || headers.contains_key("x-mandate-admin-signature");
    if signed {
        let owner = app.state.lock().await.owner();
        let mut replay = app.replay.lock().await;
        let timestamp = headers
            .get("x-mandate-admin-timestamp")
            .and_then(|v| v.to_str().ok());
        let signature = headers
            .get("x-mandate-admin-signature")
            .and_then(|v| v.to_str().ok());
        return match auth::verify_admin(
            &owner,
            timestamp,
            signature,
            method,
            path_and_query,
            body,
            now(),
            &mut replay,
        ) {
            Ok(()) => Ok(()),
            Err(e) => Err(error(StatusCode::UNAUTHORIZED, e.code(), format!("{e:?}"))),
        };
    }

    // Legacy shared secret. The dashboard still uses this. Prefer an owner
    // signature: a leaked token is enough to grant or revoke authority.
    let Some(expected) = &app.config.admin_token else {
        return Err(error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "owner signature or admin token required",
        ));
    };
    let given = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if !given.is_some_and(|g| ct_eq(g.as_bytes(), expected.as_bytes())) {
        return Err(error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "owner signature or admin token required",
        ));
    }
    warn!("admin request authenticated with the legacy bearer token");
    Ok(())
}

/// Compare secrets without an early exit, so response timing doesn't reveal
/// how much of a guessed token was right. Only the length can leak.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether a gateway path is forwarded exactly as it was classified.
pub(crate) fn is_safe_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if path.contains('\\')
        || ["%2e", "%2f", "%5c", "%00"]
            .iter()
            .any(|bad| lower.contains(bad))
    {
        return false;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    !path.is_empty()
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

const ADMIN_BODY_LIMIT: usize = 64 * 1024;

#[allow(clippy::result_large_err)]
async fn read_admin_body(
    request: Request,
) -> Result<(axum::http::request::Parts, Bytes), Response> {
    let (parts, body) = request.into_parts();
    match axum::body::to_bytes(body, ADMIN_BODY_LIMIT).await {
        Ok(b) => Ok((parts, b)),
        Err(_) => Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "BODY_TOO_LARGE",
            "admin request body over 64 KiB",
        )),
    }
}

fn path_and_query(parts: &axum::http::request::Parts) -> String {
    parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string())
}

async fn grant(State(app): State<Shared>, request: Request) -> Response {
    let (parts, body) = match read_admin_body(request).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_admin(
        &app,
        &parts.headers,
        parts.method.as_str(),
        &path_and_query(&parts),
        &body,
    )
    .await
    {
        return r;
    }
    let req: GrantRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BAD_JSON", e.to_string()),
    };
    match app.state.lock().await.grant(req, now()) {
        Ok(m) => (StatusCode::CREATED, Json(m)).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, "BAD_GRANT", e),
    }
}

#[derive(Deserialize)]
struct SubmitBody {
    mandate: Mandate,
    #[serde(default)]
    label: Option<String>,
}

async fn submit_mandate(State(app): State<Shared>, Json(body): Json<SubmitBody>) -> Response {
    match app
        .state
        .lock()
        .await
        .submit(body.mandate, body.label, now())
    {
        Ok(()) => (StatusCode::CREATED, Json(json!({ "ok": true }))).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, "BAD_MANDATE", e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevokeBody {
    mandate_id: String,
    #[serde(default)]
    reason: Option<String>,
}

async fn revoke(State(app): State<Shared>, request: Request) -> Response {
    let (parts, body) = match read_admin_body(request).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_admin(
        &app,
        &parts.headers,
        parts.method.as_str(),
        &path_and_query(&parts),
        &body,
    )
    .await
    {
        return r;
    }
    let body: RevokeBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => return error(StatusCode::BAD_REQUEST, "BAD_JSON", e.to_string()),
    };
    match app
        .state
        .lock()
        .await
        .revoke(&body.mandate_id, body.reason, now())
    {
        Ok(r) => (StatusCode::CREATED, Json(r)).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, "BAD_REVOCATION", e),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CheckpointBody {
    #[serde(default)]
    comment: Option<String>,
    /// Remember the new checkpoint as the known-good state to restore to.
    #[serde(default)]
    mark_good: bool,
}

async fn checkpoint_agent(State(app): State<Shared>, request: Request) -> Response {
    let (parts, raw) = match read_admin_body(request).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_admin(
        &app,
        &parts.headers,
        parts.method.as_str(),
        &path_and_query(&parts),
        &raw,
    )
    .await
    {
        return r;
    }
    let body: CheckpointBody = if raw.is_empty() {
        CheckpointBody::default()
    } else {
        match serde_json::from_slice(&raw) {
            Ok(b) => b,
            Err(e) => return error(StatusCode::BAD_REQUEST, "BAD_JSON", e.to_string()),
        }
    };
    let comment = body
        .comment
        .unwrap_or_else(|| "known good (mandate warden)".into());
    if let Err(e) = app
        .sprites
        .checkpoint(&app.config.agent_sprite, &comment)
        .await
    {
        return error(StatusCode::BAD_GATEWAY, "CHECKPOINT_FAILED", e);
    }
    let latest = latest_checkpoint(&app).await;
    if body.mark_good {
        let mut state = app.state.lock().await;
        state.good_checkpoint = latest.clone();
        let _ = state.save();
    }
    Json(json!({ "checkpoint": latest, "markedGood": body.mark_good })).into_response()
}

#[derive(Deserialize, Default)]
struct RestoreBody {
    #[serde(default)]
    checkpoint: Option<String>,
}

async fn restore_agent(State(app): State<Shared>, request: Request) -> Response {
    let (parts, raw) = match read_admin_body(request).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = require_admin(
        &app,
        &parts.headers,
        parts.method.as_str(),
        &path_and_query(&parts),
        &raw,
    )
    .await
    {
        return r;
    }
    let body: RestoreBody = if raw.is_empty() {
        RestoreBody::default()
    } else {
        match serde_json::from_slice(&raw) {
            Ok(b) => b,
            Err(e) => return error(StatusCode::BAD_REQUEST, "BAD_JSON", e.to_string()),
        }
    };
    let requested = body.checkpoint;
    let target = match requested {
        Some(c) => Some(c),
        None => app.state.lock().await.good_checkpoint.clone(),
    };
    let Some(target) = target else {
        return error(
            StatusCode::BAD_REQUEST,
            "NO_CHECKPOINT",
            "no checkpoint given and none marked good",
        );
    };
    match app.sprites.restore(&app.config.agent_sprite, &target).await {
        Ok(_) => Json(json!({ "restored": target })).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, "RESTORE_FAILED", e),
    }
}

/// Newest checkpoint ID of the agent Sprite, if the API lists one.
async fn latest_checkpoint(app: &App) -> Option<String> {
    let list = app
        .sprites
        .list_checkpoints(&app.config.agent_sprite)
        .await
        .ok()?;
    let items = list
        .as_array()
        .cloned()
        .or_else(|| list.get("checkpoints").and_then(Value::as_array).cloned())?;
    items
        .iter()
        .filter_map(|c| c.get("id").and_then(Value::as_str))
        .filter(|id| !id.starts_with("auto-") && *id != "Current")
        .max_by_key(|id| id.trim_start_matches('v').parse::<u64>().unwrap_or(0))
        .map(String::from)
}

/// Human-readable explanation of a denial.
fn explain(reason: &DenyReason) -> String {
    match reason {
        DenyReason::NoMandate => {
            "No mandate grants this agent this action on this resource.".into()
        }
        DenyReason::InvalidSignature { .. } => {
            "A mandate in the chain has an invalid signature.".into()
        }
        DenyReason::InvalidDelegation { .. } => {
            "The delegation chain is broken or escalates authority.".into()
        }
        DenyReason::UntrustedRoot { issuer, .. } => {
            format!("The chain's root was issued by {issuer}, not the owner.")
        }
        DenyReason::Expired { expires_at, .. } => {
            format!("A mandate in the chain expired at {expires_at}.")
        }
        DenyReason::Revoked { .. } => "The agent's mandate was revoked.".into(),
        DenyReason::AncestorRevoked { revoked, .. } => {
            format!("A mandate above the agent's ({revoked}) was revoked.")
        }
        DenyReason::ActionNotAllowed => "The mandate does not cover this action.".into(),
        DenyReason::ResourceNotAllowed => "The mandate does not cover this resource.".into(),
        DenyReason::AmountExceeded { maximum, .. } => {
            format!("Over the mandate's limit of {maximum}.")
        }
        DenyReason::RecipientNotAllowed { requested, allowed } => format!(
            "Target {} is not one of the allowed: {}.",
            requested.as_deref().unwrap_or("(none)"),
            allowed.join(", ")
        ),
    }
}

async fn github(State(app): State<Shared>, request: Request) -> Response {
    gateway(app, Provider::Github, request).await
}

async fn ollama(State(app): State<Shared>, request: Request) -> Response {
    gateway(app, Provider::Ollama, request).await
}

async fn gateway(app: Shared, provider: Provider, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body: Bytes = match axum::body::to_bytes(body, 5 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "BODY_TOO_LARGE",
                "request body over 5 MiB",
            )
        }
    };
    let method = parts.method.as_str().to_string();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();
    let path = parts
        .uri
        .path()
        .strip_prefix(provider.prefix())
        .unwrap_or("")
        .to_string();
    let upstream_path = match parts.uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.clone(),
    };
    let header = |k: &str| parts.headers.get(k).and_then(|v| v.to_str().ok());
    let t = now();

    // 1. Who is asking? The signer, not what the agent claims.
    let subject = {
        let mut replay = app.replay.lock().await;
        auth::verify(
            header("x-mandate-agent"),
            header("x-mandate-timestamp"),
            header("x-mandate-signature"),
            &method,
            &path_and_query,
            &body,
            t,
            &mut replay,
        )
    };
    let subject = match subject {
        Ok(s) => s,
        Err(e) => return error(StatusCode::UNAUTHORIZED, e.code(), format!("{e:?}")),
    };
    let known = app.state.lock().await.knows(&subject);

    // The path is classified as written but forwarded through a URL parser
    // that resolves `.` and `..`. Refuse anything that parser would rewrite,
    // or `repos/me/ok/../../them/repo` would be judged as one repository and
    // sent to another.
    if !is_safe_path(&path) {
        warn!(agent = %subject, path = %path, "refused unsafe path");
        return error(
            StatusCode::BAD_REQUEST,
            "BAD_PATH",
            "path segments may not be empty, `.` or `..`, or contain encoded dots, slashes or backslashes",
        );
    }

    // 2. What are they asking to do?
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let op = provider.classify(&method, &path, &json_body);
    let request = AuthorizationRequest {
        subject: subject.clone(),
        action: op.action.clone(),
        resource: op.resource.clone(),
        amount: None,
        recipient: op.recipient.clone(),
        timestamp: t,
    };

    let mut record = DecisionRecord {
        at: t,
        agent: subject.0.clone(),
        method: method.clone(),
        path: format!("{}/{path}", provider.name()),
        action: op.action.clone(),
        resource: op.resource.to_string(),
        recipient: op.recipient.clone(),
        decision: String::new(),
        reason: None,
        mandate_id: None,
        delegation_path: vec![],
        upstream_status: None,
        note: None,
    };

    // 3. Is it allowed?
    let decision = app.state.lock().await.authorize(&request);
    let evidence = match decision {
        AuthorizationDecision::Allow(evidence) => evidence,
        AuthorizationDecision::Deny(denial) => {
            let message = explain(&denial.reason);
            record.decision = "deny".into();
            record.reason = Some(denial.reason.code().into());
            record.mandate_id = denial.mandate_id.as_ref().map(|m| m.0.clone());
            record.delegation_path = denial.delegation_path.iter().map(|p| p.0.clone()).collect();
            if known && op.write && app.config.restore_on_deny && app.sprites.can_manage() {
                record.note = Some("agent restored to its last known-good checkpoint".into());
                spawn_restore(app.clone());
            }
            warn!(agent = %subject, action = %op.action, reason = denial.reason.code(), "deny");
            let body = json!({
                "decision": "deny",
                "reason": denial.reason.code(),
                "message": message,
                "action": op.action,
                "resource": op.resource.to_string(),
                "recipient": op.recipient,
                "mandateId": record.mandate_id,
                "delegationPath": record.delegation_path,
                "note": record.note,
            });
            // A key that never held a mandate here is a stranger: answer, but
            // don't let anyone with a fresh key fill the log or the dashboard.
            if known {
                app.state.lock().await.record(record);
            }
            return (
                StatusCode::FORBIDDEN,
                [("x-mandate-decision", "deny")],
                Json(body),
            )
                .into_response();
        }
    };

    record.decision = "allow".into();
    record.mandate_id = Some(evidence.mandate_id.0.clone());
    record.delegation_path = evidence
        .delegation_path
        .iter()
        .map(|p| p.0.clone())
        .collect();

    // 4. Allowed: snapshot the agent before any write, then forward.
    if op.write && app.config.checkpoint_on_write && app.sprites.can_manage() {
        let comment = format!("before {} on {}", op.action, op.resource);
        let done = tokio::time::timeout(
            Duration::from_secs(60),
            app.sprites.checkpoint(&app.config.agent_sprite, &comment),
        )
        .await;
        record.note = Some(match done {
            Ok(Ok(_)) => format!("agent checkpointed: {comment}"),
            Ok(Err(e)) => format!("checkpoint failed: {e}"),
            Err(_) => "checkpoint timed out".into(),
        });
    }

    let Some(route) = provider.route(&app.config) else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "NO_CONNECTOR",
            format!(
                "no {} connector or direct credential is configured",
                provider.name()
            ),
        );
    };
    let content_type = header("content-type");
    let upstream = match &route {
        Route::Connector(id) => {
            app.sprites
                .forward(
                    provider.name(),
                    id,
                    &method,
                    &upstream_path,
                    content_type,
                    body.to_vec(),
                )
                .await
        }
        Route::Direct(d) => {
            app.sprites
                .direct(
                    provider.name(),
                    &d.base,
                    d.token.as_deref(),
                    &method,
                    &upstream_path,
                    content_type,
                    body.to_vec(),
                )
                .await
        }
    };
    match upstream {
        Ok(up) => {
            record.upstream_status = Some(up.status);
            info!(agent = %subject, action = %op.action, status = up.status, "allow");
            app.state.lock().await.record(record);
            let mut res = Response::builder()
                .status(up.status)
                .header("x-mandate-decision", "allow")
                .header("x-mandate-mandate-id", evidence.mandate_id.0);
            if let Some(ct) = up.content_type {
                res = res.header("content-type", ct);
            }
            res.body(axum::body::Body::from(up.body))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Err(e) => {
            // The raw error can include the upstream URL and connection ID.
            // Keep it in the server log; the agent and /v1/state get a summary.
            warn!(agent = %subject, action = %op.action, error = %e, "upstream error");
            record.note = Some("upstream call failed".into());
            app.state.lock().await.record(record);
            error(
                StatusCode::BAD_GATEWAY,
                "UPSTREAM_ERROR",
                "the upstream call failed",
            )
        }
    }
}

fn spawn_restore(app: Shared) {
    tokio::spawn(async move {
        let Some(target) = app.state.lock().await.good_checkpoint.clone() else {
            warn!("restore on deny: no known-good checkpoint marked");
            return;
        };
        match app.sprites.restore(&app.config.agent_sprite, &target).await {
            Ok(_) => info!(checkpoint = %target, "agent restored after denied write"),
            Err(e) => warn!(error = %e, "agent restore failed"),
        }
    });
}

#[cfg(test)]
mod hardening_tests {
    use super::{ct_eq, is_safe_path};

    #[test]
    fn gateway_paths_must_be_forwarded_as_classified() {
        assert!(is_safe_path("repos/me/ok/contents/docs/a.md"));
        assert!(is_safe_path("api/chat"));
        assert!(is_safe_path("repos/me/ok/git/refs/heads/agent/work"));
        for bad in [
            "repos/me/ok/../../them/repo/contents/a.md",
            "repos/me/ok/%2e%2e/%2E%2E/them/repo",
            "repos/me/ok/..%2f..%2fthem/repo",
            "repos/me/ok/./contents",
            "repos//me/ok",
            "repos/me/ok\\..\\them",
            "repos/me/ok/%00",
            "",
        ] {
            assert!(!is_safe_path(bad), "{bad} should be refused");
        }
    }

    #[test]
    fn token_compare() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secret2"));
    }
}
