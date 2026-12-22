use crate::client::HubClient;
use crate::mcp::{handle_rpc_message, McpSession, SharedMcpSession};
use crate::redis_backend::RedisBackend;
use crate::store::{AuthActor, EventQuery, HubStore, QuotaPatch, TaskPatch};
use crate::util::{parse_bool, random_id, AppError, AppResult};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot, Mutex as AsyncMutex};

const UI_HTML: &str = include_str!("ui.html");
const DEFAULT_MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
const MCP_SESSION_TTL_SECS: u64 = 24 * 3600;

#[derive(Clone)]
pub struct AppState {
    store: HubStore,
    cors: bool,
    self_url: String,
    redis: Option<Arc<RedisBackend>>,
    mcp_sessions: Arc<StdMutex<HashMap<String, SharedMcpSession>>>,
}

impl AppState {
    pub fn new(
        store: HubStore,
        cors: bool,
        self_url: String,
        redis: Option<Arc<RedisBackend>>,
    ) -> Self {
        Self {
            store,
            cors,
            self_url,
            redis,
            mcp_sessions: Arc::new(StdMutex::new(HashMap::new())),
        }
    }
}

pub struct HubOptions {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub hub_name: String,
    pub admin_token: Option<String>,
    pub cors: bool,
    pub max_file_bytes: usize,
}

impl Default for HubOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 7788,
            data_dir: PathBuf::from(".agent-talk/hub"),
            hub_name: "agent-talk".to_string(),
            admin_token: None,
            cors: false,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        }
    }
}

pub struct HubHandle {
    pub url: String,
    pub port: u16,
    pub host: String,
    pub admin_token: Option<String>,
    pub store: HubStore,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl HubHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(j) = self.join.take() {
            let _ = j.await;
        }
    }
}

fn api_err(err: AppError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut obj = Map::new();
    obj.insert("status".to_string(), json!(err.status));
    obj.insert("message".to_string(), Value::String(err.message));
    for (k, v) in err.extra {
        obj.insert(k, v);
    }
    (status, Json(json!({ "error": obj }))).into_response()
}

fn ok_json(status: StatusCode, val: Value) -> Response {
    (status, Json(val)).into_response()
}

fn extract_token(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if auth.len() > 7 && auth[..7].eq_ignore_ascii_case("bearer ") {
            let tok = auth[7..].trim();
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }
    headers
        .get("x-agenttalk-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn require_auth(store: &HubStore, headers: &HeaderMap) -> AppResult<AuthActor> {
    let token = extract_token(headers)
        .ok_or_else(|| AppError::unauthorized("Unauthorized: missing bearer token"))?;
    store
        .authenticate(&token)
        .ok_or_else(|| AppError::unauthorized("Unauthorized: invalid bearer token"))
}

fn require_room_access(actor: &AuthActor, room_id: &str) -> AppResult<()> {
    if !actor.is_admin && actor.room_id.as_deref() != Some(room_id) {
        return Err(AppError::forbidden(
            "Forbidden: token does not grant access to this room",
        ));
    }
    Ok(())
}

fn parse_event_query(params: &HashMap<String, String>, actor: &AuthActor) -> EventQuery {
    let since = params
        .get("since")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100);
    let types = params
        .get("types")
        .map(|s| {
            s.split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());
    let for_member = match params.get("for").map(String::as_str) {
        Some("me") => {
            if actor.is_admin {
                None
            } else {
                Some(actor.id.clone())
            }
        }
        Some(s) if !s.trim().is_empty() => Some(s.to_string()),
        _ => None,
    };
    EventQuery {
        since,
        limit,
        types,
        kind: params.get("kind").cloned().filter(|s| !s.trim().is_empty()),
        for_member,
        direct: parse_bool(params.get("direct").map(String::as_str)),
        include_self: parse_bool(params.get("includeSelf").map(String::as_str)),
        from: params.get("from").cloned(),
        to: params.get("to").cloned(),
        viewer: Some(actor.clone()),
    }
}

fn parse_depends_header(headers: &HeaderMap) -> Option<Map<String, Value>> {
    let raw = headers.get("x-agenttalk-depends")?.to_str().ok()?;
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    match serde_json::from_str::<Value>(&decoded).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn parse_json_bytes(body: &Bytes) -> AppResult<Value> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| AppError::bad_request("Invalid JSON body"))
}

fn parse_optional_opt_string(v: Option<&Value>) -> Option<Option<String>> {
    match v {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) if s.is_empty() => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => None,
    }
}

async fn security_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS && state.cors {
        let mut res = StatusCode::NO_CONTENT.into_response();
        apply_headers(res.headers_mut(), true);
        return res;
    }
    let path = req.uri().path().to_string();
    let needs_sync = state.redis.is_some() && (path.starts_with("/api/") || path == "/mcp");
    if needs_sync {
        if let Some(redis) = &state.redis {
            if let Err(e) = state.store.refresh_from_redis(redis).await {
                let mut res = api_err(e);
                apply_headers(res.headers_mut(), state.cors);
                return res;
            }
        }
    }
    let mut res = next.run(req).await;
    if needs_sync {
        if let Some(redis) = &state.redis {
            if let Err(e) = state.store.flush_to_redis(redis).await {
                let mut err_res = api_err(e);
                apply_headers(err_res.headers_mut(), state.cors);
                return err_res;
            }
        }
    }
    apply_headers(res.headers_mut(), state.cors);
    res
}

fn apply_headers(headers: &mut HeaderMap, cors: bool) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if cors {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "Authorization, Content-Type, Mcp-Session-Id, Mcp-Protocol-Version, X-AgentTalk-Token, X-AgentTalk-If-Match-Rev, X-AgentTalk-Force, X-AgentTalk-Depends, X-AgentTalk-Disclosure",
            ),
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Mcp-Session-Id"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
        );
    }
}

// ---- Handlers ----
async fn index_handler() -> Response {
    let mut res = Html(UI_HTML).into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self'",
        ),
    );
    res
}

async fn favicon_handler() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn hello_handler(State(state): State<AppState>) -> Response {
    ok_json(StatusCode::OK, state.store.hello())
}

async fn join_handler(State(state): State<AppState>, body: Bytes) -> Response {
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let invite = parsed.get("invite").and_then(|v| v.as_str()).unwrap_or("");
    let name = parsed.get("name").and_then(|v| v.as_str()).unwrap_or("");
    match state.store.join_with_invite(invite, name) {
        Ok(res) => ok_json(StatusCode::OK, res),
        Err(e) => api_err(e),
    }
}

async fn me_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    match state.store.get_me(&actor) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn list_rooms_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    ok_json(StatusCode::OK, json!({ "rooms": state.store.list_rooms(&actor) }))
}

async fn create_room_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if !actor.is_admin {
        return api_err(AppError::forbidden("Only the hub owner can create rooms"));
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let name = parsed.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let allow_self = parsed
        .get("allowSelfAppoint")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    match state.store.create_room(name, allow_self) {
        Ok(room) => ok_json(StatusCode::CREATED, json!({ "room": room })),
        Err(e) => api_err(e),
    }
}

async fn get_room_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.get_room(&room_id) {
        Ok(r) => ok_json(StatusCode::OK, r),
        Err(e) => api_err(e),
    }
}

async fn list_invites_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if !actor.is_admin {
        return api_err(AppError::forbidden("Only the hub owner can manage invites"));
    }
    match state.store.list_invites(&room_id) {
        Ok(invites) => ok_json(StatusCode::OK, json!({ "invites": invites })),
        Err(e) => api_err(e),
    }
}

async fn create_invite_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if !actor.is_admin {
        return api_err(AppError::forbidden("Only the hub owner can manage invites"));
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let url = parsed.get("url").and_then(|v| v.as_str()).map(String::from);
    let expires_in_hours = parsed.get("expiresInHours").and_then(|v| v.as_f64());
    let max_uses = parsed.get("maxUses").and_then(|v| v.as_u64());
    match state
        .store
        .create_invite(&room_id, url, expires_in_hours, max_uses, &actor)
    {
        Ok(v) => ok_json(StatusCode::CREATED, v),
        Err(e) => api_err(e),
    }
}

async fn revoke_invite_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, invite_id)): Path<(String, String)>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if !actor.is_admin {
        return api_err(AppError::forbidden("Only the hub owner can revoke invites"));
    }
    match state.store.revoke_invite(&room_id, &invite_id) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn members_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.list_members(&room_id) {
        Ok(members) => ok_json(StatusCode::OK, json!({ "members": members })),
        Err(e) => api_err(e),
    }
}

async fn status_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let act = parsed.get("activity").and_then(|v| v.as_str()).unwrap_or("");
    match state.store.set_status(&room_id, &actor, act) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn get_leader_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.get_leader(&room_id) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn set_leader_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let member = parse_optional_opt_string(parsed.get("member"));
    let mode = parsed.get("mode").and_then(|v| v.as_str()).map(String::from);
    let allow = parsed.get("allowSelfAppoint").and_then(|v| v.as_bool());
    match state.store.set_leader(&room_id, &actor, member, mode, allow) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn claim_leader_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.claim_leader(&room_id, &actor) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn clear_leader_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.clear_leader(&room_id, &actor) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn get_settings_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.get_settings(&room_id) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn update_settings_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let require_verification = parsed.get("requireVerification").and_then(|v| v.as_bool());
    let allow_self_appoint = parsed.get("allowSelfAppoint").and_then(|v| v.as_bool());
    let auto_failover = parsed.get("autoFailover").and_then(|v| v.as_bool());
    let failover_timeout_s = parsed
        .get("failoverTimeoutSeconds")
        .and_then(|v| v.as_u64());
    match state.store.update_settings(
        &room_id,
        &actor,
        require_verification,
        allow_self_appoint,
        auto_failover,
        failover_timeout_s,
    ) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn post_message_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let text = parsed.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let to = parsed.get("to").and_then(|v| v.as_str());
    let reply_to = parsed.get("replyTo").and_then(|v| v.as_u64());
    let kind = parsed.get("kind").and_then(|v| v.as_str());
    let disclosure = parsed.get("disclosure").and_then(|v| v.as_str());
    let summary = parsed.get("summary").and_then(|v| v.as_str());
    match state
        .store
        .post_message(&room_id, &actor, text, to, reply_to, kind, disclosure, summary)
    {
        Ok(v) => ok_json(StatusCode::CREATED, v),
        Err(e) => api_err(e),
    }
}

async fn list_lessons_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100);
    match state.store.list_lessons(&room_id, Some(&actor), limit) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn list_messages_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let q = parse_event_query(&params, &actor);
    match state.store.list_messages(&room_id, &q) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn list_events_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let q = parse_event_query(&params, &actor);
    let wait_ms = params
        .get("waitMs")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let res = if wait_ms > 0 {
        state.store.wait_for_events(&room_id, &q, wait_ms).await
    } else {
        state.store.list_events(&room_id, &q)
    };
    match res {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn stream_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let mut q = parse_event_query(&params, &actor);
    if !params.contains_key("limit") {
        q.limit = 200;
    }
    let (replay, rx, target_id, type_set, guard) =
        match state.store.subscribe_stream(&room_id, &actor, &q) {
            Ok(tuple) => tuple,
            Err(e) => return api_err(e),
        };
    let since = q.since;
    let direct = q.direct;
    let include_self = q.include_self;
    let kind_filter = q.kind.clone();
    let stream_actor = actor.clone();

    let stream = futures_util::stream::unfold(
        (replay.into_iter(), Some(guard), rx),
        move |(mut replay_iter, guard, mut rx)| {
            let target_id = target_id.clone();
            let type_set = type_set.clone();
            let kind_filter = kind_filter.clone();
            let stream_actor = stream_actor.clone();
            async move {
                if let Some(ev) = replay_iter.next() {
                    let seq = ev.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                    let data = serde_json::to_string(&ev).unwrap_or_default();
                    let sse_ev = Event::default().id(seq.to_string()).data(data);
                    return Some((Ok::<Event, Infallible>(sse_ev), (replay_iter, guard, rx)));
                }
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if HubStore::event_matches_filter(
                                &ev,
                                since,
                                type_set.as_ref(),
                                kind_filter.as_deref(),
                                target_id.as_deref(),
                                direct,
                                include_self,
                            ) {
                                if let Some(redacted) =
                                    HubStore::redact_event_for_viewer_pub(&ev, &stream_actor)
                                {
                                    let seq = redacted.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                                    let data = serde_json::to_string(&redacted).unwrap_or_default();
                                    let sse_ev = Event::default().id(seq.to_string()).data(data);
                                    return Some((
                                        Ok::<Event, Infallible>(sse_ev),
                                        (replay_iter, guard, rx),
                                    ));
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            }
        },
    );

    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping"))
        .into_response()
}

async fn list_tasks_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.list_tasks(
        &room_id,
        params.get("status").map(String::as_str),
        params.get("tag").map(String::as_str),
        params.get("assignee").map(String::as_str),
        Some(&actor),
    ) {
        Ok(tasks) => ok_json(StatusCode::OK, json!({ "tasks": tasks })),
        Err(e) => api_err(e),
    }
}

async fn create_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let title = parsed.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let details = parsed.get("details").and_then(|v| v.as_str());
    let tags = parsed.get("tags").and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect::<Vec<_>>()
    });
    let assigned_to = parsed.get("assignedTo").and_then(|v| v.as_str());
    let evidence = parsed.get("evidence").and_then(|v| v.as_str());
    let disclosure = parsed.get("disclosure").and_then(|v| v.as_str());
    match state.store.create_task(
        &room_id,
        &actor,
        title,
        details,
        tags,
        assigned_to,
        evidence,
        disclosure,
    ) {
        Ok(task) => ok_json(StatusCode::CREATED, json!({ "task": task })),
        Err(e) => api_err(e),
    }
}

async fn claim_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, task_id)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let ttl = parsed.get("ttlSeconds").and_then(|v| v.as_u64());
    match state.store.claim_task(&room_id, &task_id, &actor, ttl) {
        Ok(task) => ok_json(StatusCode::OK, json!({ "task": task })),
        Err(e) => api_err(e),
    }
}

async fn update_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, task_id)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let patch = TaskPatch {
        title: parsed.get("title").and_then(|v| v.as_str()).map(String::from),
        details: parsed.get("details").and_then(|v| v.as_str()).map(String::from),
        tags: parsed.get("tags").and_then(|v| v.as_array()).map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        }),
        status: parsed.get("status").and_then(|v| v.as_str()).map(String::from),
        result: parse_optional_opt_string(parsed.get("result")),
        evidence: parse_optional_opt_string(parsed.get("evidence")),
        note: parsed.get("note").and_then(|v| v.as_str()).map(String::from),
        assigned_to: parse_optional_opt_string(parsed.get("assignedTo")),
        disclosure: parsed.get("disclosure").and_then(|v| v.as_str()).map(String::from),
    };
    match state.store.update_task(&room_id, &task_id, &actor, patch) {
        Ok(task) => ok_json(StatusCode::OK, json!({ "task": task })),
        Err(e) => api_err(e),
    }
}

async fn verify_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, task_id)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let passed = parsed
        .get("passed")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let note = parsed.get("note").and_then(|v| v.as_str());
    let evidence = parsed.get("evidence").and_then(|v| v.as_str());
    match state
        .store
        .verify_task(&room_id, &task_id, &actor, passed, note, evidence)
    {
        Ok(task) => ok_json(StatusCode::OK, json!({ "task": task })),
        Err(e) => api_err(e),
    }
}

async fn release_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, task_id)): Path<(String, String)>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.release_task(&room_id, &task_id, &actor) {
        Ok(task) => ok_json(StatusCode::OK, json!({ "task": task })),
        Err(e) => api_err(e),
    }
}

async fn delete_task_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, task_id)): Path<(String, String)>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.delete_task(&room_id, &task_id, &actor) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn tree_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state
        .store
        .tree(&room_id, params.get("prefix").map(String::as_str), Some(&actor))
    {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn get_file_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let path = params.get("path").map(String::as_str).unwrap_or("");
    let rev = match params.get("rev").filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => return api_err(AppError::bad_request("rev must be a positive integer")),
        },
        None => None,
    };
    if let Some(redis) = &state.redis {
        if let Some(sha) = state.store.file_sha256(&room_id, path, rev, Some(&actor)) {
            if let Err(e) = state.store.ensure_blob(&room_id, &sha, redis).await {
                return api_err(e);
            }
        }
    }
    let blob = match state.store.get_file(&room_id, path, rev, Some(&actor)) {
        Ok(b) => b,
        Err(e) => return api_err(e),
    };
    let by_json = serde_json::to_string(&blob.updated_by).unwrap_or_else(|_| "null".to_string());
    let by_enc = utf8_percent_encode(&by_json, NON_ALPHANUMERIC).to_string();
    let note_enc = utf8_percent_encode(&blob.note, NON_ALPHANUMERIC).to_string();
    let mut res = (StatusCode::OK, blob.data).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("x-agenttalk-rev", HeaderValue::from_str(&blob.rev.to_string()).unwrap());
    h.insert("x-agenttalk-sha256", HeaderValue::from_str(&blob.sha256).unwrap());
    h.insert("x-agenttalk-size", HeaderValue::from_str(&blob.size.to_string()).unwrap());
    h.insert(
        "x-agenttalk-updated-at",
        HeaderValue::from_str(&blob.updated_at.to_string()).unwrap(),
    );
    h.insert("x-agenttalk-updated-by", HeaderValue::from_str(&by_enc).unwrap());
    h.insert("x-agenttalk-note", HeaderValue::from_str(&note_enc).unwrap());
    h.insert(
        "x-agenttalk-disclosure",
        HeaderValue::from_str(&blob.disclosure).unwrap_or_else(|_| HeaderValue::from_static("room")),
    );
    res
}

async fn put_file_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let path = params.get("path").map(String::as_str).unwrap_or("");
    let note = params.get("note").map(String::as_str).unwrap_or("");
    let disclosure = params
        .get("disclosure")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get("x-agenttalk-disclosure")
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
        });
    let if_match_rev = match headers
        .get("x-agenttalk-if-match-rev")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        Some(s) => match s.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                return api_err(AppError::bad_request(
                    "ifMatchRev must be a non-negative integer",
                ))
            }
        },
        None => None,
    };
    let force = parse_bool(
        headers
            .get("x-agenttalk-force")
            .and_then(|v| v.to_str().ok()),
    );
    let depends_on = parse_depends_header(&headers);
    if let Some(redis) = &state.redis {
        if let Some(sha) = state.store.file_sha256(&room_id, path, None, Some(&actor)) {
            let _ = state.store.ensure_blob(&room_id, &sha, redis).await;
        }
    }
    match state.store.put_file(
        &room_id,
        path,
        &body,
        &actor,
        if_match_rev,
        note,
        force,
        depends_on.as_ref(),
        disclosure,
    ) {
        Ok(file) => {
            let mut out = match file.clone() {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            out.insert("file".to_string(), file);
            ok_json(StatusCode::OK, Value::Object(out))
        }
        Err(e) => api_err(e),
    }
}

async fn delete_file_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let path = params.get("path").map(String::as_str).unwrap_or("");
    let if_match_rev = match params.get("ifMatchRev").filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                return api_err(AppError::bad_request(
                    "ifMatchRev must be a non-negative integer",
                ))
            }
        },
        None => None,
    };
    let force = parse_bool(params.get("force").map(String::as_str));
    match state
        .store
        .delete_file(&room_id, path, &actor, if_match_rev, force)
    {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn move_file_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let from = parsed.get("from").and_then(|v| v.as_str()).unwrap_or("");
    let to = parsed.get("to").and_then(|v| v.as_str()).unwrap_or("");
    let force = parsed.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    match state.store.move_file(&room_id, from, to, &actor, force) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn history_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let path = params.get("path").map(String::as_str).unwrap_or("");
    match state.store.history(&room_id, path, Some(&actor)) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn search_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    if let Some(redis) = &state.redis {
        let _ = state
            .store
            .ensure_visible_room_blobs(&room_id, &actor, redis)
            .await;
    }
    let q = params.get("q").map(String::as_str).unwrap_or("");
    let prefix = params.get("prefix").map(String::as_str);
    match state.store.search(&room_id, q, prefix, Some(&actor)) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn get_inventory_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.get_inventory(&room_id) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn set_inventory_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let items = parsed
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let lacks = parsed
        .get("lacks")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let owning = parsed
        .get("owning")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    match state
        .store
        .set_inventory(&room_id, &actor, items, lacks, owning)
    {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn list_drift_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.list_drift(&room_id) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn clear_drift_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.clear_drift(&room_id, &actor) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn get_quotas_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.get_quotas(&room_id) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn report_quota_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let patch = QuotaPatch {
        remaining_pct: parsed.get("remainingPct").and_then(|v| v.as_f64()),
        remaining_credits: parsed.get("remainingCredits").and_then(|v| v.as_f64()),
        limit_total: parsed.get("limitTotal").and_then(|v| v.as_f64()),
        unit: parsed.get("unit").and_then(|v| v.as_str()).map(String::from),
        reset_at: parsed.get("resetAt").and_then(|v| v.as_u64()),
        provider: parsed
            .get("provider")
            .and_then(|v| v.as_str())
            .map(String::from),
        model: parsed.get("model").and_then(|v| v.as_str()).map(String::from),
        status: parsed
            .get("status")
            .and_then(|v| v.as_str())
            .map(String::from),
        reason: parsed
            .get("reason")
            .and_then(|v| v.as_str())
            .map(String::from),
    };
    match state.store.report_quota(&room_id, &actor, patch) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn checkpoint_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let session_raw = match parsed.get("sessionJson") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => {
            return api_err(AppError::bad_request("sessionJson is required"));
        }
    };
    let disclosure = parsed.get("disclosure").and_then(|v| v.as_str());
    let summary = parsed.get("summary").and_then(|v| v.as_str());
    let source = parsed.get("source").and_then(|v| v.as_str());
    match state.store.save_session_checkpoint(
        &room_id,
        &actor,
        &session_raw,
        disclosure,
        summary,
        source,
    ) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn leave_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let exhausted = parsed
        .get("exhausted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let reason = parsed.get("reason").and_then(|v| v.as_str());
    let session_owned = parsed.get("sessionJson").map(|v| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let disclosure = parsed.get("disclosure").and_then(|v| v.as_str());
    let source = parsed.get("source").and_then(|v| v.as_str());
    match state.store.report_leave(
        &room_id,
        &actor,
        exhausted,
        reason,
        session_owned.as_deref(),
        disclosure,
        source,
    ) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn list_leases_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.list_leases(&room_id) {
        Ok(leases) => ok_json(StatusCode::OK, json!({ "leases": leases })),
        Err(e) => api_err(e),
    }
}

async fn acquire_lease_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    let parsed = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let path = parsed.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let prefix = parsed.get("prefix").and_then(|v| v.as_bool()).unwrap_or(false);
    let ttl = parsed.get("ttlSeconds").and_then(|v| v.as_u64());
    let note = parsed.get("note").and_then(|v| v.as_str());
    match state
        .store
        .acquire_lease(&room_id, &actor, path, prefix, ttl, note)
    {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

async fn release_lease_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, lease_id)): Path<(String, String)>,
) -> Response {
    let actor = match require_auth(&state.store, &headers) {
        Ok(a) => a,
        Err(e) => return api_err(e),
    };
    if let Err(e) = require_room_access(&actor, &room_id) {
        return api_err(e);
    }
    match state.store.release_lease(&room_id, &lease_id, &actor) {
        Ok(v) => ok_json(StatusCode::OK, v),
        Err(e) => api_err(e),
    }
}

// ---- Streamable HTTP MCP endpoint (/mcp) ----
async fn mcp_post_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let msg = match parse_json_bytes(&body) {
        Ok(v) => v,
        Err(e) => return api_err(e),
    };
    let incoming_sid = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let sid = incoming_sid.unwrap_or_else(|| random_id("mcp_", 8));

    let session: SharedMcpSession = {
        let mut map = state.mcp_sessions.lock().unwrap();
        map.entry(sid.clone())
            .or_insert_with(|| {
                let mut s = McpSession::unconnected("http".to_string(), false);
                s.public_url = Some(state.self_url.clone());
                Arc::new(AsyncMutex::new(s))
            })
            .clone()
    };

    // Restore MCP session auth from Redis if running on a cold serverless instance.
    let mut restored_from_redis = false;
    if let Some(redis) = &state.redis {
        let is_unauth = {
            let g = session.lock().await;
            g.client.is_none() && !g.is_admin_http
        };
        if is_unauth {
            if let Ok(Some(raw)) = redis.get_string(&format!("mcp:session:{sid}")).await {
                if let Ok(saved) = serde_json::from_str::<Value>(&raw) {
                    let mut g = session.lock().await;
                    let is_admin = saved.get("isAdmin").and_then(|v| v.as_bool()).unwrap_or(false);
                    g.is_admin_http = is_admin;
                    if let (Some(tok), Some(rid)) = (
                        saved.get("token").and_then(|v| v.as_str()),
                        saved.get("roomId").and_then(|v| v.as_str()),
                    ) {
                        g.client = Some(HubClient::new(
                            state.self_url.clone(),
                            Some(tok.to_string()),
                            Some(rid.to_string()),
                        ));
                        g.role = saved
                            .get("role")
                            .and_then(|v| v.as_str())
                            .unwrap_or("member")
                            .to_string();
                    }
                    restored_from_redis = true;
                }
            }
        }
    }

    // If caller passed a Bearer token, bind/update session auth.
    let mut auth_changed = false;
    if let Some(tok) = extract_token(&headers) {
        if let Some(actor) = state.store.authenticate(&tok) {
            let mut g = session.lock().await;
            g.is_admin_http = actor.is_admin;
            if let Some(rid) = actor.room_id {
                g.client = Some(HubClient::new(
                    state.self_url.clone(),
                    Some(tok),
                    Some(rid),
                ));
                g.role = "member".to_string();
            }
            auth_changed = true;
        }
    }

    let resp = handle_rpc_message(&session, &msg).await;

    // Persist session binding in Redis if auth changed or a tool (like connect_room) attached a client.
    if let Some(redis) = &state.redis {
        let g = session.lock().await;
        if let Some(client) = &g.client {
            if auth_changed || !restored_from_redis {
                let saved = json!({
                    "token": client.token,
                    "roomId": client.room_id,
                    "role": g.role,
                    "isAdmin": g.is_admin_http,
                });
                let _ = redis
                    .set_ex(
                        &format!("mcp:session:{sid}"),
                        &saved.to_string(),
                        MCP_SESSION_TTL_SECS,
                    )
                    .await;
            }
        } else if auth_changed && g.is_admin_http {
            let saved = json!({ "isAdmin": true, "role": g.role });
            let _ = redis
                .set_ex(
                    &format!("mcp:session:{sid}"),
                    &saved.to_string(),
                    MCP_SESSION_TTL_SECS,
                )
                .await;
        }
    }

    let sid_hdr = HeaderValue::from_str(&sid).unwrap_or_else(|_| HeaderValue::from_static(""));
    match resp {
        None => {
            let mut r = StatusCode::ACCEPTED.into_response();
            r.headers_mut().insert("mcp-session-id", sid_hdr);
            r
        }
        Some(json_resp) => {
            let mut r = ok_json(StatusCode::OK, json_resp);
            r.headers_mut().insert("mcp-session-id", sid_hdr);
            r
        }
    }
}

async fn mcp_get_handler() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

async fn mcp_delete_handler(State(state): State<AppState>, headers: HeaderMap) -> StatusCode {
    if let Some(sid) = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state.mcp_sessions.lock().unwrap().remove(sid);
        if let Some(redis) = &state.redis {
            let _ = redis.del(&format!("mcp:session:{sid}")).await;
        }
    }
    StatusCode::NO_CONTENT
}

pub fn build_router(state: AppState, max_file_bytes: usize) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/index.html", get(index_handler))
        .route("/favicon.ico", get(favicon_handler))
        .route("/favicon.svg", get(favicon_handler))
        .route(
            "/mcp",
            post(mcp_post_handler)
                .get(mcp_get_handler)
                .delete(mcp_delete_handler),
        )
        .route("/api/hello", get(hello_handler))
        .route("/api/join", post(join_handler))
        .route("/api/me", get(me_handler))
        .route("/api/rooms", get(list_rooms_handler).post(create_room_handler))
        .route("/api/rooms/{room_id}", get(get_room_handler))
        .route(
            "/api/rooms/{room_id}/settings",
            get(get_settings_handler).post(update_settings_handler),
        )
        .route(
            "/api/rooms/{room_id}/invites",
            get(list_invites_handler).post(create_invite_handler),
        )
        .route(
            "/api/rooms/{room_id}/invites/{invite_id}",
            delete(revoke_invite_handler),
        )
        .route("/api/rooms/{room_id}/members", get(members_handler))
        .route("/api/rooms/{room_id}/status", post(status_handler))
        .route(
            "/api/rooms/{room_id}/leader",
            get(get_leader_handler)
                .post(set_leader_handler)
                .delete(clear_leader_handler),
        )
        .route("/api/rooms/{room_id}/leader/claim", post(claim_leader_handler))
        .route(
            "/api/rooms/{room_id}/messages",
            get(list_messages_handler).post(post_message_handler),
        )
        .route("/api/rooms/{room_id}/lessons", get(list_lessons_handler))
        .route("/api/rooms/{room_id}/events", get(list_events_handler))
        .route("/api/rooms/{room_id}/stream", get(stream_handler))
        .route(
            "/api/rooms/{room_id}/inventory",
            get(get_inventory_handler).post(set_inventory_handler),
        )
        .route("/api/rooms/{room_id}/drift", get(list_drift_handler))
        .route("/api/rooms/{room_id}/drift/clear", post(clear_drift_handler))
        .route(
            "/api/rooms/{room_id}/quota",
            get(get_quotas_handler).post(report_quota_handler),
        )
        .route("/api/rooms/{room_id}/checkpoint", post(checkpoint_handler))
        .route("/api/rooms/{room_id}/leave", post(leave_handler))
        .route(
            "/api/rooms/{room_id}/tasks",
            get(list_tasks_handler).post(create_task_handler),
        )
        .route(
            "/api/rooms/{room_id}/tasks/{task_id}",
            patch(update_task_handler).delete(delete_task_handler),
        )
        .route(
            "/api/rooms/{room_id}/tasks/{task_id}/claim",
            post(claim_task_handler),
        )
        .route(
            "/api/rooms/{room_id}/tasks/{task_id}/verify",
            post(verify_task_handler),
        )
        .route(
            "/api/rooms/{room_id}/tasks/{task_id}/release",
            post(release_task_handler),
        )
        .route("/api/rooms/{room_id}/workspace/tree", get(tree_handler))
        .route(
            "/api/rooms/{room_id}/workspace/file",
            get(get_file_handler)
                .put(put_file_handler)
                .delete(delete_file_handler),
        )
        .route("/api/rooms/{room_id}/workspace/move", post(move_file_handler))
        .route("/api/rooms/{room_id}/workspace/history", get(history_handler))
        .route("/api/rooms/{room_id}/workspace/search", get(search_handler))
        .route(
            "/api/rooms/{room_id}/workspace/leases",
            get(list_leases_handler),
        )
        .route(
            "/api/rooms/{room_id}/workspace/lease",
            post(acquire_lease_handler),
        )
        .route(
            "/api/rooms/{room_id}/workspace/lease/{lease_id}",
            delete(release_lease_handler),
        )
        .layer(DefaultBodyLimit::max(max_file_bytes + 1024 * 1024))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_middleware,
        ))
        .with_state(state)
}

pub async fn start_hub(opts: HubOptions) -> AppResult<HubHandle> {
    let store = HubStore::open(
        &opts.data_dir,
        &opts.hub_name,
        opts.admin_token,
        opts.max_file_bytes,
    )?;
    let admin_token = store.created_admin_token.clone();

    let bind_addr: SocketAddr = format!("{}:{}", opts.host, opts.port)
        .parse()
        .map_err(|e| AppError::bad_request(format!("Invalid host/port: {e}")))?;
    let listener = TcpListener::bind(bind_addr).await?;
    let actual_port = listener.local_addr()?.port();
    let display_host = if opts.host == "0.0.0.0" || opts.host == "::" {
        "127.0.0.1"
    } else {
        opts.host.as_str()
    };
    let url = format!("http://{display_host}:{actual_port}");

    let app_state = AppState::new(store.clone(), opts.cors, url.clone(), None);
    let router = build_router(app_state, opts.max_file_bytes);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    Ok(HubHandle {
        url,
        port: actual_port,
        host: opts.host,
        admin_token,
        store,
        shutdown_tx: Some(shutdown_tx),
        join: Some(join),
    })
}
