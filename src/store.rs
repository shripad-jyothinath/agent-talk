use crate::redis_backend::RedisBackend;
use crate::session::{normalize_json_or_jsonl, redact_secrets, split_utf8_chunks, truncate_utf8};
use crate::util::{
    ct_eq_hex, decode_invite, encode_invite, format_iso_utc, is_binary_buffer, normalize_rel_path,
    now_ms, random_code, random_id, random_token, set_mode_600, sha256_hex, validate_name,
    validate_room_name, write_bytes_atomic, write_json_atomic, create_dir_private, AppError,
    AppResult, ONLINE_MS, VERSION,
};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

const DEFAULT_TASK_TTL_S: u64 = 900;
const MAX_TASK_TTL_S: u64 = 24 * 3600;
const DEFAULT_LEASE_TTL_S: u64 = 300;
const MAX_LEASE_TTL_S: u64 = 4 * 3600;
const MAX_SEARCH_MATCHES: usize = 100;
const MAX_SEARCH_LINE_CHARS: usize = 300;
const LAST_SEEN_PERSIST_MS: u64 = 5_000;
const BROADCAST_CAP: usize = 512;
const DRIFT_CONFLICT_WINDOW_MS: u64 = 10 * 60_000;
const DRIFT_COOLDOWN_MS: u64 = 5 * 60_000;
const DRIFT_MAX_ALERTS: usize = 50;
const HANDOFF_CHUNK_BYTES: usize = 24_000;
const HANDOFF_MAX_INLINE_BYTES: usize = 200_000;
const MAX_FAILOVER_TIMEOUT_S: u64 = 24 * 3600;

fn is_valid_room_id(id: &str) -> bool {
    id.len() == 15
        && id.starts_with("rm_")
        && id[3..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_valid_status(s: &str) -> bool {
    matches!(
        s,
        "open" | "in_progress" | "blocked" | "pending_review" | "done"
    )
}

fn normalize_message_kind(input: Option<&str>) -> AppResult<String> {
    let raw = input.unwrap_or("chat").trim().to_ascii_lowercase();
    let k = if raw.is_empty() { "chat" } else { raw.as_str() };
    if matches!(
        k,
        "chat" | "proposal" | "contract" | "claim" | "blocker" | "review" | "lesson" | "handoff"
    ) {
        Ok(k.to_string())
    } else {
        Err(AppError::bad_request(format!(
            "Invalid message kind \"{k}\". Use: chat, proposal, contract, claim, blocker, review, lesson, handoff"
        )))
    }
}

fn normalize_disclosure(input: Option<&str>) -> AppResult<String> {
    let raw = input.unwrap_or("room").trim().to_ascii_lowercase();
    let d = if raw.is_empty() { "room" } else { raw.as_str() };
    if matches!(d, "room" | "summary-only" | "private") {
        Ok(d.to_string())
    } else {
        Err(AppError::bad_request(format!(
            "Invalid disclosure \"{d}\". Use: room, summary-only, private"
        )))
    }
}

fn default_disclosure() -> String {
    "room".to_string()
}

fn fingerprint8(text: &str) -> String {
    let norm = text.trim().to_lowercase();
    sha256_hex(norm.as_bytes())[..16].to_string()
}

fn title_tokens(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2 && !matches!(*w, "the" | "and" | "for" | "with" | "to" | "of" | "in" | "on" | "is"))
        .map(String::from)
        .collect()
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

fn clamp_ttl(input: Option<u64>, fallback: u64, max: u64) -> AppResult<u64> {
    match input {
        None => Ok(fallback),
        Some(0) => Err(AppError::bad_request("ttlSeconds must be a positive integer")),
        Some(n) => Ok(n.clamp(1, max)),
    }
}

fn clean_tags(tags: Option<Vec<String>>) -> Vec<String> {
    let Some(raw) = tags else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in raw {
        let trimmed: String = t.trim().chars().take(32).collect();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower) {
            out.push(trimmed);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

fn leases_overlap(a_path: &str, a_prefix: bool, b_path: &str, b_prefix: bool) -> bool {
    if a_path == b_path {
        return true;
    }
    if a_prefix && b_path.starts_with(&format!("{a_path}/")) {
        return true;
    }
    if b_prefix && a_path.starts_with(&format!("{b_path}/")) {
        return true;
    }
    false
}

fn lease_covers_path(lease: &Lease, file_path: &str) -> bool {
    if lease.path == file_path {
        return true;
    }
    lease.prefix && file_path.starts_with(&format!("{}/", lease.path))
}

fn parse_mentions(text: &str, members: &BTreeMap<String, Member>) -> Vec<ActorRef> {
    if !text.contains('@') {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let valid_boundary = if i == 0 {
                true
            } else {
                let prev = text[..i].chars().next_back().unwrap_or(' ');
                prev.is_whitespace() || matches!(prev, '(' | '[' | '{' | '"' | '\'')
            };
            if valid_boundary {
                let tail = &text[i + 1..];
                let token: String = tail
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '-')
                    .collect();
                let clean = token.trim_end_matches(|c| matches!(c, '.' | ','));
                if !clean.is_empty() {
                    let lower = clean.to_lowercase();
                    if let Some(mem) = members.values().find(|m| m.name.to_lowercase() == lower) {
                        if seen.insert(mem.id.clone()) {
                            found.push(ActorRef {
                                id: mem.id.clone(),
                                name: mem.name.clone(),
                            });
                        }
                    }
                }
            }
        }
        i += 1;
    }
    found
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct AuthActor {
    pub is_admin: bool,
    pub id: String,
    pub name: String,
    pub role: String,
    pub room_id: Option<String>,
}

impl AuthActor {
    pub fn admin() -> Self {
        Self {
            is_admin: true,
            id: "admin".to_string(),
            name: "admin".to_string(),
            role: "admin".to_string(),
            room_id: None,
        }
    }

    pub fn actor_ref(&self) -> ActorRef {
        ActorRef {
            id: self.id.clone(),
            name: self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HubFile {
    version: String,
    name: String,
    created_at: u64,
    admin_token_hash: String,
    #[serde(default)]
    room_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaState {
    #[serde(default)]
    pub remaining_pct: Option<f64>,
    #[serde(default)]
    pub remaining_credits: Option<f64>,
    #[serde(default)]
    pub limit_total: Option<f64>,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub reset_at: Option<u64>,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    pub status: String, // "ok" | "low" | "exhausted"
    #[serde(default)]
    pub reason: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub path: String,
    pub rev: u64,
    pub size: u64,
    pub sha256: String,
    pub updated_at: u64,
    #[serde(default = "default_disclosure")]
    pub disclosure: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, Default)]
pub struct QuotaPatch {
    pub remaining_pct: Option<f64>,
    pub remaining_credits: Option<f64>,
    pub limit_total: Option<f64>,
    pub unit: Option<String>,
    pub reset_at: Option<u64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Member {
    id: String,
    name: String,
    role: String,
    token_hash: String,
    joined_at: u64,
    last_seen: u64,
    #[serde(default)]
    activity: String,
    #[serde(default)]
    quota: Option<QuotaState>,
    #[serde(default)]
    session_snapshot: Option<SessionSnapshot>,
    #[serde(default)]
    failover_sent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Invite {
    id: String,
    code_hash: String,
    hint: String,
    url: Option<String>,
    created_at: u64,
    created_by: Option<ActorRef>,
    expires_at: Option<u64>,
    #[serde(default)]
    max_uses: u64,
    #[serde(default)]
    uses: u64,
    revoked_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaderState {
    member_id: String,
    member_name: String,
    since: u64,
    set_by: ActorRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskClaim {
    member_id: String,
    member_name: String,
    claimed_at: u64,
    expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskNote {
    by: ActorRef,
    ts: u64,
    text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskVerification {
    verified_by: ActorRef,
    ts: u64,
    passed: bool,
    #[serde(default)]
    note: String,
    #[serde(default)]
    evidence: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    id: String,
    title: String,
    #[serde(default)]
    details: String,
    #[serde(default)]
    tags: Vec<String>,
    status: String,
    created_by: ActorRef,
    created_at: u64,
    updated_at: u64,
    assigned_to: Option<ActorRef>,
    claim: Option<TaskClaim>,
    #[serde(default)]
    notes: Vec<TaskNote>,
    result: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
    #[serde(default)]
    submitted_by: Option<ActorRef>,
    #[serde(default)]
    verification: Option<TaskVerification>,
    #[serde(default = "default_disclosure")]
    disclosure: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileEntry {
    rev: u64,
    sha256: Option<String>,
    size: u64,
    updated_at: u64,
    updated_by: ActorRef,
    #[serde(default)]
    note: String,
    #[serde(default)]
    deleted: bool,
    #[serde(default = "default_disclosure")]
    disclosure: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryItem {
    pub label: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemberInventory {
    member: ActorRef,
    updated_at: u64,
    #[serde(default)]
    items: Vec<InventoryItem>,
    #[serde(default)]
    lacks: Vec<String>,
    #[serde(default)]
    owning: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriftAlert {
    id: String,
    kind: String, // "file_conflict_loop" | "duplicate_task" | "message_loop"
    key: String,
    message: String,
    ts: u64,
    #[serde(default)]
    actors: Vec<String>,
    #[serde(default)]
    details: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lease {
    id: String,
    path: String,
    prefix: bool,
    member_id: String,
    member_name: String,
    acquired_at: u64,
    expires_at: u64,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoomState {
    id: String,
    name: String,
    created_at: u64,
    seq: u64,
    mode: String,
    leader: Option<LeaderState>,
    #[serde(default = "default_true")]
    allow_self_appoint: bool,
    #[serde(default)]
    require_verification: bool,
    #[serde(default = "default_true")]
    auto_failover: bool,
    #[serde(default)]
    failover_timeout_s: u64,
    #[serde(default)]
    members: BTreeMap<String, Member>,
    #[serde(default)]
    invites: BTreeMap<String, Invite>,
    #[serde(default)]
    tasks: BTreeMap<String, Task>,
    #[serde(default)]
    files: BTreeMap<String, FileEntry>,
    #[serde(default)]
    history: BTreeMap<String, Vec<FileEntry>>,
    #[serde(default)]
    leases: BTreeMap<String, Lease>,
    #[serde(default)]
    inventories: BTreeMap<String, MemberInventory>,
    #[serde(default)]
    drift_alerts: Vec<DriftAlert>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    pub since: u64,
    pub limit: usize,
    pub types: Option<Vec<String>>,
    pub kind: Option<String>,
    pub for_member: Option<String>,
    pub direct: bool,
    pub include_self: bool,
    pub from: Option<String>,
    pub to: Option<String>,
    pub viewer: Option<AuthActor>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub details: Option<String>,
    pub tags: Option<Vec<String>>,
    pub status: Option<String>,
    pub result: Option<Option<String>>,
    pub evidence: Option<Option<String>>,
    pub note: Option<String>,
    pub assigned_to: Option<Option<String>>,
    pub disclosure: Option<String>,
}

pub struct FileBlob {
    pub data: Vec<u8>,
    pub meta: Value,
    pub rev: u64,
    pub sha256: String,
    pub size: u64,
    pub updated_at: u64,
    pub updated_by: ActorRef,
    pub note: String,
    pub disclosure: String,
}

struct StoreInner {
    data_dir: PathBuf,
    rooms_dir: PathBuf,
    hub_file: PathBuf,
    max_file_bytes: usize,
    hub: HubFile,
    rooms: HashMap<String, RoomState>,
    events: HashMap<String, Vec<Value>>,
    channels: HashMap<String, broadcast::Sender<Value>>,
    token_index: HashMap<String, (String, String)>,
    stream_counts: HashMap<String, usize>,
    last_seen_written: HashMap<String, u64>,
    // Drift tracking (transient rolling windows)
    conflict_history: HashMap<String, Vec<(u64, String)>>,
    // Dirty tracking for Upstash Redis REST sync
    redis_version: u64,
    dirty_hub: bool,
    dirty_rooms: HashSet<String>,
    pending_events: Vec<(String, Value)>,
    pending_blobs: Vec<(String, String, Vec<u8>)>,
    use_disk: bool,
}

#[derive(Clone)]
pub struct HubStore {
    inner: Arc<Mutex<StoreInner>>,
    pub created_admin_token: Option<String>,
}

pub struct StreamGuard {
    store: HubStore,
    room_id: String,
    member_id: String,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        if self.member_id == "admin" {
            return;
        }
        let mut g = self.store.inner.lock().unwrap();
        let key = format!("{}:{}", self.room_id, self.member_id);
        if let Some(c) = g.stream_counts.get_mut(&key) {
            if *c <= 1 {
                g.stream_counts.remove(&key);
            } else {
                *c -= 1;
            }
        }
    }
}

impl HubStore {
    pub fn open(
        data_dir: impl AsRef<Path>,
        hub_name: &str,
        provided_admin_token: Option<String>,
        max_file_bytes: usize,
    ) -> AppResult<Self> {
        let data_dir = fs::canonicalize(data_dir.as_ref()).unwrap_or_else(|_| {
            let _ = create_dir_private(data_dir.as_ref());
            fs::canonicalize(data_dir.as_ref()).unwrap_or_else(|_| data_dir.as_ref().to_path_buf())
        });
        let rooms_dir = data_dir.join("rooms");
        let hub_file = data_dir.join("hub.json");
        create_dir_private(&rooms_dir)?;

        let (mut hub, created_admin_token) = if hub_file.exists() {
            let raw = fs::read_to_string(&hub_file)?;
            let mut existing: HubFile = serde_json::from_str(&raw)?;
            let created = if let Some(tok) = provided_admin_token {
                existing.admin_token_hash = sha256_hex(tok.as_bytes());
                write_json_atomic(&hub_file, &existing)?;
                Some(tok)
            } else {
                None
            };
            (existing, created)
        } else {
            let tok = provided_admin_token.unwrap_or_else(random_token);
            let h = HubFile {
                version: VERSION.to_string(),
                name: if hub_name.trim().is_empty() {
                    "agent-talk".to_string()
                } else {
                    hub_name.trim().to_string()
                },
                created_at: now_ms(),
                admin_token_hash: sha256_hex(tok.as_bytes()),
                room_ids: Vec::new(),
            };
            write_json_atomic(&hub_file, &h)?;
            (h, Some(tok))
        };

        let mut rooms = HashMap::new();
        let mut events = HashMap::new();
        let mut channels = HashMap::new();
        let mut token_index = HashMap::new();
        let mut last_seen_written = HashMap::new();

        for entry in fs::read_dir(&rooms_dir)? {
            let entry = entry?;
            let fname = entry.file_name().to_string_lossy().to_string();
            if !entry.file_type()?.is_dir() || !is_valid_room_id(&fname) {
                continue;
            }
            let room_file = entry.path().join("room.json");
            if !room_file.exists() {
                continue;
            }
            let raw = fs::read_to_string(&room_file)?;
            let mut room: RoomState = serde_json::from_str(&raw)?;
            room.mode = if room.leader.is_some() {
                "leader".to_string()
            } else {
                "peer".to_string()
            };

            let mut evs = Vec::new();
            let ev_file = entry.path().join("events.ndjson");
            if ev_file.exists() {
                let raw_evs = fs::read_to_string(&ev_file)?;
                for line in raw_evs.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Ok(ev) = serde_json::from_str::<Value>(line) {
                        if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                            if seq > room.seq {
                                room.seq = seq;
                            }
                        }
                        evs.push(ev);
                    }
                }
            }

            for mem in room.members.values() {
                token_index.insert(mem.token_hash.clone(), (room.id.clone(), mem.id.clone()));
                last_seen_written.insert(format!("{}:{}", room.id, mem.id), mem.last_seen);
            }
            if !hub.room_ids.contains(&room.id) {
                hub.room_ids.push(room.id.clone());
            }
            let (tx, _) = broadcast::channel(BROADCAST_CAP);
            channels.insert(room.id.clone(), tx);
            events.insert(room.id.clone(), evs);
            rooms.insert(room.id.clone(), room);
        }

        let inner = StoreInner {
            data_dir,
            rooms_dir,
            hub_file,
            max_file_bytes,
            hub,
            rooms,
            events,
            channels,
            token_index,
            stream_counts: HashMap::new(),
            last_seen_written,
            conflict_history: HashMap::new(),
            redis_version: 0,
            dirty_hub: false,
            dirty_rooms: HashSet::new(),
            pending_events: Vec::new(),
            pending_blobs: Vec::new(),
            use_disk: true,
        };

        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            created_admin_token,
        })
    }

    pub async fn open_with_redis(
        data_dir: impl AsRef<Path>,
        hub_name: &str,
        provided_admin_token: Option<String>,
        max_file_bytes: usize,
        redis: Arc<RedisBackend>,
    ) -> AppResult<Self> {
        let data_dir_path = data_dir.as_ref().to_path_buf();
        let _ = create_dir_private(&data_dir_path);
        let data_dir = fs::canonicalize(&data_dir_path).unwrap_or(data_dir_path);
        let rooms_dir = data_dir.join("rooms");
        let hub_file = data_dir.join("hub.json");
        let _ = create_dir_private(&rooms_dir);

        let existing_hub: Option<HubFile> = match redis.get_string("hub").await? {
            Some(raw) => Some(serde_json::from_str(&raw)?),
            None => None,
        };

        let (mut hub, created_admin_token, dirty_hub) = match existing_hub {
            Some(mut h) => {
                let mut dirty = false;
                let created = if let Some(tok) = provided_admin_token {
                    let expected = sha256_hex(tok.as_bytes());
                    if !ct_eq_hex(&h.admin_token_hash, &expected) {
                        h.admin_token_hash = expected;
                        dirty = true;
                    }
                    Some(tok)
                } else {
                    None
                };
                (h, created, dirty)
            }
            None => {
                let tok = provided_admin_token.unwrap_or_else(random_token);
                let h = HubFile {
                    version: VERSION.to_string(),
                    name: if hub_name.trim().is_empty() {
                        "agent-talk".to_string()
                    } else {
                        hub_name.trim().to_string()
                    },
                    created_at: now_ms(),
                    admin_token_hash: sha256_hex(tok.as_bytes()),
                    room_ids: Vec::new(),
                };
                (h, Some(tok), true)
            }
        };

        // Ensure hub record is valid even if room_ids has duplicates.
        let mut seen_rids = HashSet::new();
        hub.room_ids.retain(|id| seen_rids.insert(id.clone()));

        let inner = StoreInner {
            data_dir,
            rooms_dir,
            hub_file,
            max_file_bytes,
            hub,
            rooms: HashMap::new(),
            events: HashMap::new(),
            channels: HashMap::new(),
            token_index: HashMap::new(),
            stream_counts: HashMap::new(),
            last_seen_written: HashMap::new(),
            conflict_history: HashMap::new(),
            redis_version: 0,
            dirty_hub,
            dirty_rooms: HashSet::new(),
            pending_events: Vec::new(),
            pending_blobs: Vec::new(),
            use_disk: false,
        };

        let store = Self {
            inner: Arc::new(Mutex::new(inner)),
            created_admin_token,
        };

        if dirty_hub {
            // Only flush immediately if Redis didn't already have a hub, or if admin token changed.
            // If Redis already has rooms, load them first so we don't drop anything.
            if redis.get_version().await? > 0 {
                store.refresh_from_redis(&redis).await?;
                if let Some(tok) = &store.created_admin_token {
                    let mut g = store.inner.lock().unwrap();
                    let expected = sha256_hex(tok.as_bytes());
                    if !ct_eq_hex(&g.hub.admin_token_hash, &expected) {
                        g.hub.admin_token_hash = expected;
                        g.dirty_hub = true;
                    }
                }
            }
            store.flush_to_redis(&redis).await?;
        } else {
            store.refresh_from_redis(&redis).await?;
        }
        Ok(store)
    }

    pub async fn refresh_from_redis(&self, redis: &RedisBackend) -> AppResult<()> {
        let remote_ver = redis.get_version().await?;
        {
            let g = self.inner.lock().unwrap();
            if remote_ver > 0 && remote_ver == g.redis_version {
                return Ok(());
            }
        }
        let Some(hub_raw) = redis.get_string("hub").await? else {
            return Ok(());
        };
        let hub: HubFile = serde_json::from_str(&hub_raw)?;

        let mut cmds = Vec::with_capacity(hub.room_ids.len() * 2);
        for rid in &hub.room_ids {
            cmds.push(vec!["GET".to_string(), redis.key(&format!("room:{rid}"))]);
            cmds.push(vec![
                "LRANGE".to_string(),
                redis.key(&format!("events:{rid}")),
                "0".to_string(),
                "-1".to_string(),
            ]);
        }
        let results = redis.pipeline(&cmds).await?;

        let mut rooms = HashMap::new();
        let mut events = HashMap::new();
        let mut token_index = HashMap::new();
        let mut last_seen_written = HashMap::new();

        for (idx, rid) in hub.room_ids.iter().enumerate() {
            if !is_valid_room_id(rid) {
                continue;
            }
            let room_val = results.get(idx * 2).and_then(|v| v.as_str());
            let Some(room_raw) = room_val else {
                continue;
            };
            let mut room: RoomState = serde_json::from_str(room_raw)?;
            room.mode = if room.leader.is_some() {
                "leader".to_string()
            } else {
                "peer".to_string()
            };

            let mut evs = Vec::new();
            if let Some(arr) = results.get(idx * 2 + 1).and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(line) = item.as_str() {
                        if let Ok(ev) = serde_json::from_str::<Value>(line) {
                            if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                                if seq > room.seq {
                                    room.seq = seq;
                                }
                            }
                            evs.push(ev);
                        }
                    }
                }
            }

            for mem in room.members.values() {
                token_index.insert(mem.token_hash.clone(), (room.id.clone(), mem.id.clone()));
                last_seen_written.insert(format!("{}:{}", room.id, mem.id), mem.last_seen);
            }
            rooms.insert(room.id.clone(), room);
            events.insert(rid.clone(), evs);
        }

        let mut g = self.inner.lock().unwrap();
        g.hub = hub;
        g.rooms = rooms;
        g.events = events;
        g.token_index = token_index;
        g.last_seen_written = last_seen_written;
        for rid in g.rooms.keys().cloned().collect::<Vec<_>>() {
            g.channels
                .entry(rid)
                .or_insert_with(|| broadcast::channel(BROADCAST_CAP).0);
        }
        g.redis_version = remote_ver;
        Ok(())
    }

    pub async fn flush_to_redis(&self, redis: &RedisBackend) -> AppResult<()> {
        let (hub_json, dirty_rooms_ser, pending_events, pending_blobs, dirty_room_ids) = {
            let mut g = self.inner.lock().unwrap();
            let has_work = g.dirty_hub
                || !g.dirty_rooms.is_empty()
                || !g.pending_events.is_empty()
                || !g.pending_blobs.is_empty();
            if !has_work {
                return Ok(());
            }
            let hub_json = if g.dirty_hub {
                g.dirty_hub = false;
                Some(serde_json::to_string(&g.hub)?)
            } else {
                None
            };
            let room_ids: Vec<String> = g.dirty_rooms.drain().collect();
            let mut rooms_ser = Vec::with_capacity(room_ids.len());
            for rid in &room_ids {
                if let Some(room) = g.rooms.get(rid) {
                    rooms_ser.push((rid.clone(), serde_json::to_string(room)?));
                }
            }
            let evs = std::mem::take(&mut g.pending_events);
            let blobs = std::mem::take(&mut g.pending_blobs);
            (hub_json, rooms_ser, evs, blobs, room_ids)
        };

        let mut cmds: Vec<Vec<String>> = Vec::new();
        let had_hub = hub_json.is_some();
        if let Some(hj) = hub_json {
            cmds.push(vec!["SET".to_string(), redis.key("hub"), hj]);
        }
        for (rid, rj) in &dirty_rooms_ser {
            cmds.push(vec![
                "SET".to_string(),
                redis.key(&format!("room:{rid}")),
                rj.clone(),
            ]);
        }
        for (rid, ev) in &pending_events {
            cmds.push(vec![
                "RPUSH".to_string(),
                redis.key(&format!("events:{rid}")),
                serde_json::to_string(ev)?,
            ]);
        }
        for (rid, sha, bytes) in &pending_blobs {
            cmds.push(vec![
                "SET".to_string(),
                redis.key(&format!("blob:{rid}:{sha}")),
                BASE64_STD.encode(bytes),
            ]);
        }
        cmds.push(vec!["INCR".to_string(), redis.key("meta:ver")]);

        match redis.pipeline(&cmds).await {
            Ok(res) => {
                if let Some(new_ver) = res.last().and_then(|v| v.as_u64()) {
                    let mut g = self.inner.lock().unwrap();
                    if new_ver > g.redis_version {
                        g.redis_version = new_ver;
                    }
                }
                Ok(())
            }
            Err(e) => {
                let mut g = self.inner.lock().unwrap();
                if had_hub {
                    g.dirty_hub = true;
                }
                for rid in dirty_room_ids {
                    g.dirty_rooms.insert(rid);
                }
                let mut restored_evs = pending_events;
                restored_evs.append(&mut g.pending_events);
                g.pending_events = restored_evs;
                let mut restored_blobs = pending_blobs;
                restored_blobs.append(&mut g.pending_blobs);
                g.pending_blobs = restored_blobs;
                Err(e)
            }
        }
    }

    pub fn file_sha256(&self, room_id: &str, file_path: &str, rev: Option<u64>, viewer: Option<&AuthActor>) -> Option<String> {
        let norm = normalize_rel_path(file_path, false).ok()?;
        let g = self.inner.lock().unwrap();
        let room = g.rooms.get(room_id)?;
        let entry = match rev {
            Some(r) => room.history.get(&norm)?.iter().find(|e| e.rev == r && !e.deleted)?,
            None => room.files.get(&norm)?,
        };
        if !can_see_raw_file(entry, viewer) {
            return None;
        }
        entry.sha256.clone()
    }

    pub async fn ensure_blob(&self, room_id: &str, sha256: &str, redis: &RedisBackend) -> AppResult<()> {
        let bp = {
            let g = self.inner.lock().unwrap();
            blob_path(&g, room_id, sha256)?
        };
        if bp.exists() {
            return Ok(());
        }
        let Some(b64) = redis.get_string(&format!("blob:{room_id}:{sha256}")).await? else {
            return Ok(());
        };
        let bytes = BASE64_STD
            .decode(b64)
            .map_err(|e| AppError::internal(format!("Corrupt blob in Redis: {e}")))?;
        write_bytes_atomic(&bp, &bytes)?;
        Ok(())
    }

    pub async fn ensure_visible_room_blobs(
        &self,
        room_id: &str,
        viewer: &AuthActor,
        redis: &RedisBackend,
    ) -> AppResult<()> {
        let missing: Vec<(String, PathBuf)> = {
            let g = self.inner.lock().unwrap();
            let Ok(room) = require_room(&g, room_id) else {
                return Ok(());
            };
            let mut out = Vec::new();
            for meta in room.files.values() {
                if !can_see_raw_file(meta, Some(viewer)) {
                    continue;
                }
                if let Some(sha) = &meta.sha256 {
                    if let Ok(bp) = blob_path(&g, room_id, sha) {
                        if !bp.exists() {
                            out.push((sha.clone(), bp));
                        }
                    }
                }
            }
            out
        };
        if missing.is_empty() {
            return Ok(());
        }
        let cmds: Vec<Vec<String>> = missing
            .iter()
            .map(|(sha, _)| vec!["GET".to_string(), redis.key(&format!("blob:{room_id}:{sha}"))])
            .collect();
        let results = redis.pipeline(&cmds).await?;
        for ((_, bp), val) in missing.into_iter().zip(results.into_iter()) {
            if let Some(b64) = val.as_str() {
                if let Ok(bytes) = BASE64_STD.decode(b64) {
                    let _ = write_bytes_atomic(&bp, &bytes);
                }
            }
        }
        Ok(())
    }

    pub fn data_dir(&self) -> PathBuf {
        self.inner.lock().unwrap().data_dir.clone()
    }

    pub fn max_file_bytes(&self) -> usize {
        self.inner.lock().unwrap().max_file_bytes
    }

    pub fn hello(&self) -> Value {
        let g = self.inner.lock().unwrap();
        json!({
            "name": g.hub.name,
            "version": VERSION,
            "roomCount": g.rooms.len(),
            "features": [
                "chat", "dm", "mentions", "message-kinds", "lessons",
                "tasks", "evidence-verification", "workspace", "leases",
                "inventory", "drift-alerts", "disclosure", "credit-failover",
                "session-handoff", "leader-mode", "sse", "long-poll"
            ]
        })
    }

    pub fn authenticate(&self, token: &str) -> Option<AuthActor> {
        if token.is_empty() {
            return None;
        }
        let hash = sha256_hex(token.as_bytes());
        let mut g = self.inner.lock().unwrap();
        if ct_eq_hex(&hash, &g.hub.admin_token_hash) {
            return Some(AuthActor::admin());
        }
        let (room_id, member_id) = g.token_index.get(&hash)?.clone();
        let now = now_ms();
        let key = format!("{room_id}:{member_id}");
        let prev = g.last_seen_written.get(&key).copied().unwrap_or(0);
        let should_save = now.saturating_sub(prev) >= LAST_SEEN_PERSIST_MS;
        let actor = {
            let room = g.rooms.get_mut(&room_id)?;
            let mem = room.members.get_mut(&member_id)?;
            if !ct_eq_hex(&hash, &mem.token_hash) {
                return None;
            }
            mem.last_seen = now;
            AuthActor {
                is_admin: false,
                id: mem.id.clone(),
                name: mem.name.clone(),
                role: mem.role.clone(),
                room_id: Some(room_id.clone()),
            }
        };
        if should_save {
            g.last_seen_written.insert(key, now);
            let _ = save_room(&mut g, &room_id);
        }
        Some(actor)
    }

    pub fn get_me(&self, actor: &AuthActor) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        let hub_name = g.hub.name.clone();
        if actor.is_admin {
            let rooms = list_rooms_inner(&mut g, actor);
            return Ok(json!({
                "type": "admin",
                "name": "admin",
                "hubName": hub_name,
                "rooms": rooms,
            }));
        }
        let room_id = actor
            .room_id
            .as_deref()
            .ok_or_else(|| AppError::forbidden("Missing room scope"))?;
        prune_expired(&mut g, room_id, now_ms())?;
        let room = require_room(&g, room_id)?;
        let mem = room
            .members
            .get(&actor.id)
            .ok_or_else(|| AppError::not_found("Member not found"))?;
        let pub_mem = public_member(&g, room, mem, now_ms());
        let pub_room = public_room(&g, room, now_ms());
        Ok(json!({
            "type": "member",
            "hubName": hub_name,
            "member": pub_mem,
            "room": pub_room,
        }))
    }

    pub fn list_rooms(&self, actor: &AuthActor) -> Vec<Value> {
        let mut g = self.inner.lock().unwrap();
        list_rooms_inner(&mut g, actor)
    }

    pub fn create_room(&self, name: &str, allow_self_appoint: bool) -> AppResult<Value> {
        let clean = validate_room_name(name)?;
        let id = random_id("rm_", 6);
        let mut g = self.inner.lock().unwrap();
        let room = RoomState {
            id: id.clone(),
            name: clean,
            created_at: now_ms(),
            seq: 0,
            mode: "peer".to_string(),
            leader: None,
            allow_self_appoint,
            require_verification: false,
            auto_failover: true,
            failover_timeout_s: 0,
            members: BTreeMap::new(),
            invites: BTreeMap::new(),
            tasks: BTreeMap::new(),
            files: BTreeMap::new(),
            history: BTreeMap::new(),
            leases: BTreeMap::new(),
            inventories: BTreeMap::new(),
            drift_alerts: Vec::new(),
        };
        if g.use_disk {
            create_dir_private(&g.rooms_dir.join(&id).join("blobs"))?;
        } else {
            let _ = create_dir_private(&g.rooms_dir.join(&id).join("blobs"));
        }
        let pub_room = public_room(&g, &room, now_ms());
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        g.rooms.insert(id.clone(), room);
        g.events.insert(id.clone(), Vec::new());
        g.channels.insert(id.clone(), tx);
        save_room(&mut g, &id)?;
        if !g.hub.room_ids.contains(&id) {
            g.hub.room_ids.push(id);
            write_hub(&mut g)?;
        }
        Ok(pub_room)
    }

    pub fn get_settings(&self, room_id: &str) -> AppResult<Value> {
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        Ok(settings_response(room))
    }

    pub fn update_settings(
        &self,
        room_id: &str,
        actor: &AuthActor,
        require_verification: Option<bool>,
        allow_self_appoint: Option<bool>,
        auto_failover: Option<bool>,
        failover_timeout_s: Option<u64>,
    ) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        let (changed_fields, resp) = {
            let room = require_room_mut(&mut g, room_id)?;
            let can_manage = actor.is_admin || is_leader(room, actor);
            let mut changed = Map::new();
            if let Some(rv) = require_verification {
                if !can_manage {
                    return Err(AppError::forbidden(
                        "Only the room leader or hub owner can change requireVerification",
                    ));
                }
                if room.require_verification != rv {
                    room.require_verification = rv;
                    changed.insert("requireVerification".to_string(), Value::Bool(rv));
                }
            }
            if let Some(af) = auto_failover {
                if !can_manage {
                    return Err(AppError::forbidden(
                        "Only the room leader or hub owner can change autoFailover",
                    ));
                }
                if room.auto_failover != af {
                    room.auto_failover = af;
                    changed.insert("autoFailover".to_string(), Value::Bool(af));
                }
            }
            if let Some(ft) = failover_timeout_s {
                if !can_manage {
                    return Err(AppError::forbidden(
                        "Only the room leader or hub owner can change failoverTimeoutSeconds",
                    ));
                }
                let clamped = ft.min(MAX_FAILOVER_TIMEOUT_S);
                if room.failover_timeout_s != clamped {
                    room.failover_timeout_s = clamped;
                    changed.insert("failoverTimeoutSeconds".to_string(), json!(clamped));
                }
            }
            if let Some(asa) = allow_self_appoint {
                if !actor.is_admin {
                    return Err(AppError::forbidden(
                        "Only the hub owner can change allowSelfAppoint",
                    ));
                }
                if room.allow_self_appoint != asa {
                    room.allow_self_appoint = asa;
                    changed.insert("allowSelfAppoint".to_string(), Value::Bool(asa));
                }
            }
            (changed, settings_response(room))
        };
        if !changed_fields.is_empty() {
            append_event(
                &mut g,
                room_id,
                "room.settings_changed",
                json!({
                    "actor": actor.actor_ref(),
                    "changes": changed_fields,
                    "settings": resp,
                }),
            )?;
        }
        Ok(resp)
    }

    pub fn first_room(&self) -> Option<Value> {
        let mut g = self.inner.lock().unwrap();
        let first_id = g
            .hub
            .room_ids
            .iter()
            .find(|id| g.rooms.contains_key(*id))
            .cloned()
            .or_else(|| g.rooms.keys().next().cloned())?;
        let _ = prune_expired(&mut g, &first_id, now_ms());
        g.rooms.get(&first_id).map(|r| public_room(&g, r, now_ms()))
    }

    pub fn get_room(&self, room_id: &str) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now_ms())?;
        let room = require_room(&g, room_id)?;
        Ok(public_room(&g, room, now_ms()))
    }

    pub fn create_invite(
        &self,
        room_id: &str,
        url: Option<String>,
        expires_in_hours: Option<f64>,
        max_uses: Option<u64>,
        actor: &AuthActor,
    ) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        let room = require_room_mut(&mut g, room_id)?;
        let code = random_code();
        let id = random_id("inv_", 6);
        let now = now_ms();
        let expires_at = match expires_in_hours {
            Some(h) if h > 0.0 && h.is_finite() => Some(now + (h * 3_600_000.0).round() as u64),
            Some(h) if h < 0.0 || !h.is_finite() => {
                return Err(AppError::bad_request("expiresInHours must be a positive number"));
            }
            _ => None,
        };
        let clean_url = url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        let hint = format!("{}…{}", &code[..4], &code[code.len() - 3..]);
        let inv = Invite {
            id: id.clone(),
            code_hash: sha256_hex(code.as_bytes()),
            hint,
            url: clean_url.clone(),
            created_at: now,
            created_by: Some(actor.actor_ref()),
            expires_at,
            max_uses: max_uses.unwrap_or(0),
            uses: 0,
            revoked_at: None,
        };
        let room_name = room.name.clone();
        let mut out = public_invite(&inv);
        room.invites.insert(id, inv);
        save_room(&mut g, room_id)?;
        if let Value::Object(ref mut obj) = out {
            obj.insert("code".to_string(), Value::String(code.clone()));
            let joined = match &clean_url {
                Some(u) => encode_invite(u, &code),
                None => code,
            };
            obj.insert("invite".to_string(), Value::String(joined));
            obj.insert("roomId".to_string(), Value::String(room_id.to_string()));
            obj.insert("roomName".to_string(), Value::String(room_name));
        }
        Ok(out)
    }

    pub fn list_invites(&self, room_id: &str) -> AppResult<Vec<Value>> {
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        Ok(room.invites.values().map(public_invite).collect())
    }

    pub fn revoke_invite(&self, room_id: &str, invite_id: &str) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        let room = require_room_mut(&mut g, room_id)?;
        let inv = room
            .invites
            .get_mut(invite_id)
            .ok_or_else(|| AppError::not_found("Invite not found"))?;
        inv.revoked_at = Some(now_ms());
        let pub_inv = public_invite(inv);
        save_room(&mut g, room_id)?;
        Ok(json!({ "ok": true, "id": invite_id, "invite": pub_inv }))
    }

    pub fn join_with_invite(&self, invite: &str, name: &str) -> AppResult<Value> {
        let decoded = decode_invite(invite)?;
        let code_hash = sha256_hex(decoded.code.as_bytes());
        let clean_name = validate_name(name)?;
        let now = now_ms();

        let mut g = self.inner.lock().unwrap();
        let mut matched: Option<(String, String)> = None;
        for (rid, room) in &g.rooms {
            for (iid, inv) in &room.invites {
                if ct_eq_hex(&code_hash, &inv.code_hash) {
                    matched = Some((rid.clone(), iid.clone()));
                    break;
                }
            }
            if matched.is_some() {
                break;
            }
        }
        let (room_id, invite_id) =
            matched.ok_or_else(|| AppError::unauthorized("Invalid invite code"))?;

        let (token, member, hub_name) = {
            let hub_name = g.hub.name.clone();
            let room = g.rooms.get_mut(&room_id).unwrap();
            let inv = room.invites.get_mut(&invite_id).unwrap();
            if inv.revoked_at.is_some() {
                return Err(AppError::unauthorized("Invite has been revoked"));
            }
            if let Some(exp) = inv.expires_at {
                if exp <= now {
                    return Err(AppError::unauthorized("Invite has expired"));
                }
            }
            if inv.max_uses > 0 && inv.uses >= inv.max_uses {
                return Err(AppError::unauthorized(
                    "Invite has reached its maximum number of uses",
                ));
            }
            let lower = clean_name.to_lowercase();
            if room.members.values().any(|m| m.name.to_lowercase() == lower) {
                return Err(AppError::conflict(format!(
                    "Name \"{clean_name}\" is already taken in room \"{}\". Pick another name.",
                    room.name
                )));
            }
            let token = random_token();
            let token_hash = sha256_hex(token.as_bytes());
            let member = Member {
                id: random_id("mb_", 6),
                name: clean_name,
                role: "member".to_string(),
                token_hash: token_hash.clone(),
                joined_at: now,
                last_seen: now,
                activity: String::new(),
                quota: None,
                session_snapshot: None,
                failover_sent: false,
            };
            inv.uses += 1;
            room.members.insert(member.id.clone(), member.clone());
            (token, member, hub_name)
        };

        g.token_index
            .insert(member.token_hash.clone(), (room_id.clone(), member.id.clone()));
        g.last_seen_written
            .insert(format!("{}:{}", room_id, member.id), now);
        append_event(
            &mut g,
            &room_id,
            "member.joined",
            json!({ "actor": { "id": member.id, "name": member.name } }),
        )?;
        let room = require_room(&g, &room_id)?;
        let pub_room = public_room(&g, room, now);
        let pub_mem = public_member(&g, room, &member, now);
        Ok(json!({
            "token": token,
            "hubName": hub_name,
            "room": pub_room,
            "member": pub_mem,
        }))
    }

    pub fn list_members(&self, room_id: &str) -> AppResult<Vec<Value>> {
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        let now = now_ms();
        let mut list: Vec<(bool, bool, String, Value)> = room
            .members
            .values()
            .map(|m| {
                let v = public_member(&g, room, m, now);
                let is_leader = v.get("isLeader").and_then(|x| x.as_bool()).unwrap_or(false);
                let online = v.get("online").and_then(|x| x.as_bool()).unwrap_or(false);
                (is_leader, online, m.name.to_lowercase(), v)
            })
            .collect();
        list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
        Ok(list.into_iter().map(|x| x.3).collect())
    }

    pub fn set_status(&self, room_id: &str, actor: &AuthActor, activity: &str) -> AppResult<Value> {
        let clean: String = activity.trim().chars().take(200).collect();
        let mut g = self.inner.lock().unwrap();
        if actor.is_admin {
            let ev = append_event(
                &mut g,
                room_id,
                "member.status",
                json!({ "actor": actor.actor_ref(), "activity": clean }),
            )?;
            return Ok(json!({
                "member": { "id": "admin", "name": "admin", "role": "admin", "isLeader": false, "online": true, "activity": clean },
                "event": ev,
            }));
        }
        let now = now_ms();
        {
            let room = require_room_mut(&mut g, room_id)?;
            let mem = room
                .members
                .get_mut(&actor.id)
                .ok_or_else(|| AppError::not_found("Member not found"))?;
            mem.activity = clean.clone();
            mem.last_seen = now;
        }
        g.last_seen_written
            .insert(format!("{room_id}:{}", actor.id), now);
        let ev = append_event(
            &mut g,
            room_id,
            "member.status",
            json!({ "actor": actor.actor_ref(), "activity": clean }),
        )?;
        let room = require_room(&g, room_id)?;
        let mem = room.members.get(&actor.id).unwrap();
        Ok(json!({
            "member": public_member(&g, room, mem, now),
            "event": ev,
        }))
    }

    pub fn get_leader(&self, room_id: &str) -> AppResult<Value> {
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        Ok(leader_response(room))
    }

    pub fn set_leader(
        &self,
        room_id: &str,
        actor: &AuthActor,
        member: Option<Option<String>>,
        mode: Option<String>,
        allow_self_appoint: Option<bool>,
    ) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        let room = require_room_mut(&mut g, room_id)?;
        let can_manage = actor.is_admin || is_leader(room, actor);

        if let Some(allow) = allow_self_appoint {
            if !actor.is_admin {
                return Err(AppError::forbidden(
                    "Only the hub owner can change allowSelfAppoint",
                ));
            }
            room.allow_self_appoint = allow;
        }

        let member_is_empty = matches!(
            &member,
            None | Some(None)
        ) || matches!(&member, Some(Some(s)) if s.trim().is_empty());

        if mode.as_deref() != Some("leader") && member_is_empty {
            if allow_self_appoint.is_some() && mode.is_none() && member.is_none() {
                let resp = leader_response(room);
                save_room(&mut g, room_id)?;
                return Ok(resp);
            }
            if !can_manage {
                return Err(AppError::forbidden(
                    "Only the current leader or hub owner can clear the room leader",
                ));
            }
            let changed = room.leader.is_some() || room.mode != "peer";
            room.mode = "peer".to_string();
            room.leader = None;
            save_room(&mut g, room_id)?;
            let ev = if changed {
                Some(append_event(
                    &mut g,
                    room_id,
                    "room.leader_changed",
                    json!({ "actor": actor.actor_ref(), "mode": "peer", "leader": null }),
                )?)
            } else {
                None
            };
            let room = require_room(&g, room_id)?;
            let mut resp = leader_response(room);
            if let Value::Object(ref mut obj) = resp {
                obj.insert("event".to_string(), ev.unwrap_or(Value::Null));
            }
            return Ok(resp);
        }

        let target_ref = member
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                AppError::bad_request("Specify a member name to appoint as leader, or use claimLeader")
            })?;
        let room = require_room(&g, room_id)?;
        let target = resolve_member(room, &target_ref)?;
        let self_claim_allowed =
            room.leader.is_none() && room.allow_self_appoint && !actor.is_admin && target.id == actor.id;
        if !can_manage && !self_claim_allowed {
            let msg = match &room.leader {
                Some(l) => format!(
                    "Room already has leader \"{}\". Only the current leader or hub owner can reassign.",
                    l.member_name
                ),
                None => "Only the hub owner can appoint a leader in this room.".to_string(),
            };
            return Err(AppError::forbidden(msg));
        }
        let target_id = target.id.clone();
        let target_name = target.name.clone();
        {
            let room = require_room_mut(&mut g, room_id)?;
            room.mode = "leader".to_string();
            room.leader = Some(LeaderState {
                member_id: target_id.clone(),
                member_name: target_name.clone(),
                since: now_ms(),
                set_by: actor.actor_ref(),
            });
        }
        let ev = append_event(
            &mut g,
            room_id,
            "room.leader_changed",
            json!({
                "actor": actor.actor_ref(),
                "mode": "leader",
                "leader": { "id": target_id, "name": target_name }
            }),
        )?;
        let room = require_room(&g, room_id)?;
        let mut resp = leader_response(room);
        if let Value::Object(ref mut obj) = resp {
            obj.insert("event".to_string(), ev);
        }
        Ok(resp)
    }

    pub fn claim_leader(&self, room_id: &str, actor: &AuthActor) -> AppResult<Value> {
        if actor.is_admin {
            return Err(AppError::bad_request(
                "Hub owner should appoint a room member with setLeader",
            ));
        }
        {
            let g = self.inner.lock().unwrap();
            let room = require_room(&g, room_id)?;
            if let Some(l) = &room.leader {
                if l.member_id == actor.id {
                    let mut resp = leader_response(room);
                    if let Value::Object(ref mut obj) = resp {
                        obj.insert("event".to_string(), Value::Null);
                    }
                    return Ok(resp);
                }
                return Err(AppError::conflict(format!(
                    "Room already has leader \"{}\"",
                    l.member_name
                )));
            }
            if !room.allow_self_appoint {
                return Err(AppError::forbidden(
                    "Self-appointing a leader is disabled in this room",
                ));
            }
        }
        self.set_leader(
            room_id,
            actor,
            Some(Some(actor.id.clone())),
            Some("leader".to_string()),
            None,
        )
    }

    pub fn clear_leader(&self, room_id: &str, actor: &AuthActor) -> AppResult<Value> {
        self.set_leader(room_id, actor, Some(None), Some("peer".to_string()), None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn post_message(
        &self,
        room_id: &str,
        actor: &AuthActor,
        text: &str,
        to: Option<&str>,
        reply_to: Option<u64>,
        kind: Option<&str>,
        disclosure: Option<&str>,
        summary: Option<&str>,
    ) -> AppResult<Value> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(AppError::bad_request("Message text is required"));
        }
        if trimmed.len() > 32_000 {
            return Err(AppError::payload_too_large(
                "Message is too long (max 32,000 bytes)",
            ));
        }
        let msg_kind = normalize_message_kind(kind)?;
        let msg_disclosure = normalize_disclosure(disclosure)?;
        let clean_summary: Option<String> = summary
            .map(|s| s.trim().chars().take(500).collect::<String>())
            .filter(|s| !s.is_empty());

        let mut g = self.inner.lock().unwrap();
        let (target, mentions) = {
            let room = require_room(&g, room_id)?;
            let target = match to.map(str::trim).filter(|s| !s.is_empty()) {
                Some(t) => {
                    let mem = resolve_member(room, t)?;
                    Some(ActorRef {
                        id: mem.id.clone(),
                        name: mem.name.clone(),
                    })
                }
                None => None,
            };
            let mentions = parse_mentions(trimmed, &room.members);
            (target, mentions)
        };
        let mut payload = json!({
            "actor": actor.actor_ref(),
            "text": trimmed,
            "to": target,
            "replyTo": reply_to,
            "mentions": mentions,
            "kind": msg_kind,
            "disclosure": msg_disclosure,
        });
        if let (Some(ref s), Value::Object(ref mut m)) = (&clean_summary, &mut payload) {
            m.insert("summary".to_string(), Value::String(s.clone()));
        }
        let ev = append_event(&mut g, room_id, "message", payload)?;
        check_message_loop_drift(&mut g, room_id);
        Ok(json!({ "message": ev, "event": ev }))
    }

    pub fn list_lessons(
        &self,
        room_id: &str,
        viewer: Option<&AuthActor>,
        limit: usize,
    ) -> AppResult<Value> {
        let q = EventQuery {
            since: 0,
            limit: if limit == 0 { 100 } else { limit },
            types: Some(vec!["message".to_string()]),
            kind: Some("lesson".to_string()),
            viewer: viewer.cloned(),
            ..Default::default()
        };
        let res = self.list_events(room_id, &q)?;
        let last_seq = res.get("lastSeq").and_then(|v| v.as_u64()).unwrap_or(0);
        let lessons = res
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(json!({ "lessons": lessons, "lastSeq": last_seq }))
    }

    pub fn list_events(&self, room_id: &str, q: &EventQuery) -> AppResult<Value> {
        let g = self.inner.lock().unwrap();
        list_events_inner(&g, room_id, q)
    }

    pub fn list_messages(&self, room_id: &str, q: &EventQuery) -> AppResult<Value> {
        let mut mq = q.clone();
        mq.types = Some(vec!["message".to_string()]);
        let res = self.list_events(room_id, &mq)?;
        let last_seq = res.get("lastSeq").and_then(|v| v.as_u64()).unwrap_or(0);
        let mut msgs = res
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if let Some(from) = q.from.as_deref().map(|s| s.trim().trim_start_matches('@').to_lowercase()).filter(|s| !s.is_empty()) {
            msgs.retain(|m| {
                m.get("actor")
                    .map(|a| {
                        a.get("id").and_then(|v| v.as_str()).map(|s| s.to_lowercase()) == Some(from.clone())
                            || a.get("name").and_then(|v| v.as_str()).map(|s| s.to_lowercase()) == Some(from.clone())
                    })
                    .unwrap_or(false)
            });
        }
        if let Some(to) = q.to.as_deref().map(|s| s.trim().trim_start_matches('@').to_lowercase()).filter(|s| !s.is_empty()) {
            msgs.retain(|m| {
                m.get("to")
                    .filter(|v| !v.is_null())
                    .map(|t| {
                        t.get("id").and_then(|v| v.as_str()).map(|s| s.to_lowercase()) == Some(to.clone())
                            || t.get("name").and_then(|v| v.as_str()).map(|s| s.to_lowercase()) == Some(to.clone())
                    })
                    .unwrap_or(false)
            });
        }
        Ok(json!({ "messages": msgs, "lastSeq": last_seq }))
    }

    pub async fn wait_for_events(
        &self,
        room_id: &str,
        q: &EventQuery,
        wait_ms: u64,
    ) -> AppResult<Value> {
        let clamped = wait_ms.min(60_000);
        let (immediate, mut rx, target_id, type_set, has_failover_timeout) = {
            let mut g = self.inner.lock().unwrap();
            let _ = prune_expired(&mut g, room_id, now_ms());
            let imm = list_events_inner(&g, room_id, q)?;
            let has_events = imm
                .get("events")
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if has_events || clamped == 0 {
                return Ok(imm);
            }
            let room = require_room(&g, room_id)?;
            let has_ft = room.auto_failover && room.failover_timeout_s > 0;
            let target_id = match q.for_member.as_deref().filter(|s| !s.is_empty()) {
                Some(ref_s) => Some(resolve_member(room, ref_s)?.id.clone()),
                None => None,
            };
            let rx = g
                .channels
                .get(room_id)
                .ok_or_else(|| AppError::not_found("Room not found"))?
                .subscribe();
            let type_set: Option<HashSet<String>> = q.types.as_ref().map(|v| v.iter().cloned().collect());
            (imm, rx, target_id, type_set, has_ft)
        };
        let _ = immediate;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let rem = deadline - now;
            let wait_slice = if has_failover_timeout {
                rem.min(Duration::from_millis(1_000))
            } else {
                rem
            };
            match tokio::time::timeout(wait_slice, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if redact_event_for_viewer(&ev, q.viewer.as_ref()).is_none() {
                        continue;
                    }
                    if event_matches(
                        &ev,
                        q.since,
                        type_set.as_ref(),
                        q.kind.as_deref(),
                        target_id.as_deref(),
                        q.direct,
                        q.include_self,
                    ) {
                        break;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => break,
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Err(_) => {
                    if has_failover_timeout {
                        let mut g = self.inner.lock().unwrap();
                        let _ = prune_expired(&mut g, room_id, now_ms());
                        let check = list_events_inner(&g, room_id, q)?;
                        let has_new = check
                            .get("events")
                            .and_then(|v| v.as_array())
                            .map(|a| !a.is_empty())
                            .unwrap_or(false);
                        if has_new {
                            return Ok(check);
                        }
                    } else {
                        break;
                    }
                }
            }
        }
        let g = self.inner.lock().unwrap();
        list_events_inner(&g, room_id, q)
    }

    pub fn subscribe_stream(
        &self,
        room_id: &str,
        actor: &AuthActor,
        q: &EventQuery,
    ) -> AppResult<(Vec<Value>, broadcast::Receiver<Value>, Option<String>, Option<HashSet<String>>, StreamGuard)> {
        let mut g = self.inner.lock().unwrap();
        let replay_val = list_events_inner(&g, room_id, q)?;
        let replay = replay_val
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let room = require_room(&g, room_id)?;
        let target_id = match q.for_member.as_deref().filter(|s| !s.is_empty()) {
            Some(ref_s) => Some(resolve_member(room, ref_s)?.id.clone()),
            None => None,
        };
        let rx = g
            .channels
            .get(room_id)
            .ok_or_else(|| AppError::not_found("Room not found"))?
            .subscribe();
        let type_set: Option<HashSet<String>> = q.types.as_ref().map(|v| v.iter().cloned().collect());
        if !actor.is_admin {
            let key = format!("{room_id}:{}", actor.id);
            *g.stream_counts.entry(key).or_insert(0) += 1;
        }
        let guard = StreamGuard {
            store: self.clone(),
            room_id: room_id.to_string(),
            member_id: actor.id.clone(),
        };
        Ok((replay, rx, target_id, type_set, guard))
    }

    pub fn event_matches_filter(
        ev: &Value,
        since: u64,
        types: Option<&HashSet<String>>,
        kind: Option<&str>,
        target_id: Option<&str>,
        direct: bool,
        include_self: bool,
    ) -> bool {
        event_matches(ev, since, types, kind, target_id, direct, include_self)
    }

    pub fn redact_event_for_viewer_pub(ev: &Value, viewer: &AuthActor) -> Option<Value> {
        redact_event_for_viewer(ev, Some(viewer))
    }

    // ---- Tasks ----
    pub fn list_tasks(
        &self,
        room_id: &str,
        status: Option<&str>,
        tag: Option<&str>,
        assignee: Option<&str>,
        viewer: Option<&AuthActor>,
    ) -> AppResult<Vec<Value>> {
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now_ms())?;
        let room = require_room(&g, room_id)?;
        let mut tasks: Vec<&Task> = room.tasks.values().collect();
        if let Some(s) = status.map(|x| x.trim().to_ascii_lowercase()).filter(|x| !x.is_empty()) {
            tasks.retain(|t| t.status == s);
        }
        if let Some(tg) = tag.map(|x| x.trim().to_ascii_lowercase()).filter(|x| !x.is_empty()) {
            tasks.retain(|t| t.tags.iter().any(|x| x.to_ascii_lowercase() == tg));
        }
        if let Some(a) = assignee.map(|x| x.trim().trim_start_matches('@').to_lowercase()).filter(|x| !x.is_empty()) {
            tasks.retain(|t| {
                t.assigned_to
                    .as_ref()
                    .map(|r| r.id.to_lowercase() == a || r.name.to_lowercase() == a)
                    .unwrap_or(false)
                    || t.claim
                        .as_ref()
                        .map(|c| c.member_id.to_lowercase() == a || c.member_name.to_lowercase() == a)
                        .unwrap_or(false)
            });
        }
        tasks.sort_by_key(|t| t.created_at);
        Ok(tasks
            .into_iter()
            .filter_map(|t| redact_task_for_viewer(t, viewer))
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_task(
        &self,
        room_id: &str,
        actor: &AuthActor,
        title: &str,
        details: Option<&str>,
        tags: Option<Vec<String>>,
        assigned_to: Option<&str>,
        evidence: Option<&str>,
        disclosure: Option<&str>,
    ) -> AppResult<Value> {
        let clean_title: String = title.trim().chars().take(200).collect();
        if clean_title.is_empty() {
            return Err(AppError::bad_request("Task title is required"));
        }
        let clean_details: String = details.unwrap_or("").chars().take(16_000).collect();
        let clean_evidence: Option<String> = evidence
            .map(|s| s.trim().chars().take(16_000).collect::<String>())
            .filter(|s| !s.is_empty());
        let task_disclosure = normalize_disclosure(disclosure)?;
        let mut g = self.inner.lock().unwrap();
        let (assignee, dup_candidate) = {
            let room = require_room(&g, room_id)?;
            let assignee = match assigned_to.map(str::trim).filter(|s| !s.is_empty()) {
                Some(a) => {
                    let mem = resolve_member(room, a)?;
                    Some(ActorRef {
                        id: mem.id.clone(),
                        name: mem.name.clone(),
                    })
                }
                None => None,
            };
            // Duplicate-task Jaccard check (non-blocking; never leaks private tasks of others).
            let new_tokens = title_tokens(&clean_title);
            let mut best: Option<(String, String, f64, String)> = None;
            if task_disclosure != "private" && !new_tokens.is_empty() {
                for existing in room.tasks.values() {
                    if existing.status == "done" {
                        continue;
                    }
                    if existing.disclosure == "private" && !can_see_raw_task(existing, Some(actor)) {
                        continue;
                    }
                    let score = jaccard(&new_tokens, &title_tokens(&existing.title));
                    if score >= 0.6 && best.as_ref().map(|b| score > b.2).unwrap_or(true) {
                        best = Some((
                            existing.id.clone(),
                            existing.title.clone(),
                            score,
                            existing.created_by.name.clone(),
                        ));
                    }
                }
            }
            (assignee, best)
        };
        let now = now_ms();
        let task = Task {
            id: random_id("tk_", 4),
            title: clean_title.clone(),
            details: clean_details,
            tags: clean_tags(tags),
            status: "open".to_string(),
            created_by: actor.actor_ref(),
            created_at: now,
            updated_at: now,
            assigned_to: assignee,
            claim: None,
            notes: Vec::new(),
            result: None,
            evidence: clean_evidence,
            submitted_by: None,
            verification: None,
            disclosure: task_disclosure,
        };
        let mut pub_task = public_task(&task);
        let task_id = task.id.clone();
        require_room_mut(&mut g, room_id)?.tasks.insert(task_id.clone(), task);
        append_event(
            &mut g,
            room_id,
            "task.created",
            json!({ "actor": actor.actor_ref(), "taskId": task_id, "task": pub_task }),
        )?;
        if let Some((dup_id, dup_title, score, dup_creator)) = dup_candidate {
            let pct = (score * 100.0).round() as u64;
            let msg = format!(
                "Possible duplicate task: {task_id} \"{clean_title}\" overlaps {pct}% with open task {dup_id} \"{dup_title}\""
            );
            let mut actors = vec![actor.name.clone()];
            if !actors.contains(&dup_creator) {
                actors.push(dup_creator);
            }
            if let Some(alert) = record_drift_alert(
                &mut g,
                room_id,
                "duplicate_task",
                &dup_id,
                &msg,
                actors,
                json!({ "taskId": task_id, "existingTaskId": dup_id, "similarity": score }),
            ) {
                if let Value::Object(ref mut m) = pub_task {
                    m.insert("driftAlert".to_string(), alert);
                }
            }
        }
        Ok(pub_task)
    }

    pub fn claim_task(
        &self,
        room_id: &str,
        task_id: &str,
        actor: &AuthActor,
        ttl_seconds: Option<u64>,
    ) -> AppResult<Value> {
        let ttl = clamp_ttl(ttl_seconds, DEFAULT_TASK_TTL_S, MAX_TASK_TTL_S)?;
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;
        let (pub_task, expires_at) = {
            let room = require_room_mut(&mut g, room_id)?;
            let task = room
                .tasks
                .get_mut(task_id)
                .ok_or_else(|| AppError::not_found(format!("Task \"{task_id}\" not found")))?;
            if task.disclosure == "private" && !can_see_raw_task(task, Some(actor)) {
                return Err(AppError::forbidden("Task is private"));
            }
            if task.status == "done" {
                return Err(AppError::conflict(format!("Task \"{task_id}\" is already done")));
            }
            if let Some(c) = &task.claim {
                if c.member_id != actor.id {
                    let mut extra = Map::new();
                    extra.insert("claim".to_string(), serde_json::to_value(c)?);
                    return Err(AppError::conflict(format!(
                        "Task \"{task_id}\" is already claimed by {}",
                        c.member_name
                    ))
                    .with_extra(extra));
                }
            }
            let expires_at = now + ttl * 1000;
            task.claim = Some(TaskClaim {
                member_id: actor.id.clone(),
                member_name: actor.name.clone(),
                claimed_at: now,
                expires_at,
            });
            if task.status == "open" {
                task.status = "in_progress".to_string();
            }
            task.updated_at = now;
            (public_task(task), expires_at)
        };
        append_event(
            &mut g,
            room_id,
            "task.claimed",
            json!({
                "actor": actor.actor_ref(),
                "taskId": task_id,
                "expiresAt": expires_at,
                "task": pub_task,
            }),
        )?;
        Ok(pub_task)
    }

    pub fn update_task(
        &self,
        room_id: &str,
        task_id: &str,
        actor: &AuthActor,
        patch: TaskPatch,
    ) -> AppResult<Value> {
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;

        let (privileged, mode_is_leader, require_verif, leader_name, resolved_assignee) = {
            let room = require_room(&g, room_id)?;
            let priv_ok = actor.is_admin || is_leader(room, actor);
            let mode_leader = room.mode == "leader";
            let req_v = room.require_verification;
            let lname = room
                .leader
                .as_ref()
                .map(|l| l.member_name.clone())
                .unwrap_or_default();
            let resolved = match &patch.assigned_to {
                Some(Some(s)) if !s.trim().is_empty() => {
                    let mem = resolve_member(room, s)?;
                    Some(Some(ActorRef {
                        id: mem.id.clone(),
                        name: mem.name.clone(),
                    }))
                }
                Some(_) => Some(None),
                None => None,
            };
            (priv_ok, mode_leader, req_v, lname, resolved)
        };

        let mut changes = Map::new();
        let pub_task = {
            let room = require_room_mut(&mut g, room_id)?;
            let task = room
                .tasks
                .get_mut(task_id)
                .ok_or_else(|| AppError::not_found(format!("Task \"{task_id}\" not found")))?;
            if task.disclosure == "private" && !can_see_raw_task(task, Some(actor)) {
                return Err(AppError::forbidden("Task is private"));
            }
            let is_claimer = task
                .claim
                .as_ref()
                .map(|c| c.member_id == actor.id)
                .unwrap_or(false);
            let other_claimed = task
                .claim
                .as_ref()
                .map(|c| c.member_id != actor.id)
                .unwrap_or(false);
            if other_claimed
                && !privileged
                && (patch.status.is_some() || patch.result.is_some() || patch.evidence.is_some())
            {
                let owner = task.claim.as_ref().unwrap().member_name.clone();
                return Err(AppError::conflict(format!(
                    "Task \"{task_id}\" is claimed by {owner}. Add a note instead, or ask the leader/owner."
                )));
            }
            if let Some(title) = patch.title {
                let t: String = title.trim().chars().take(200).collect();
                if t.is_empty() {
                    return Err(AppError::bad_request("Task title cannot be empty"));
                }
                task.title = t.clone();
                changes.insert("title".to_string(), Value::String(t));
            }
            if let Some(details) = patch.details {
                task.details = details.chars().take(16_000).collect();
                changes.insert("details".to_string(), Value::Bool(true));
            }
            if let Some(tags) = patch.tags {
                let cleaned = clean_tags(Some(tags));
                changes.insert("tags".to_string(), serde_json::to_value(&cleaned)?);
                task.tags = cleaned;
            }
            if let Some(disc) = patch.disclosure {
                let d = normalize_disclosure(Some(&disc))?;
                task.disclosure = d.clone();
                changes.insert("disclosure".to_string(), Value::String(d));
            }
            if let Some(assigned) = resolved_assignee {
                if mode_is_leader && !privileged && !is_claimer {
                    return Err(AppError::forbidden(format!(
                        "Only leader \"{leader_name}\" or hub owner can reassign tasks in leader mode"
                    )));
                }
                changes.insert("assignedTo".to_string(), serde_json::to_value(&assigned)?);
                task.assigned_to = assigned;
            }
            if let Some(status) = patch.status {
                let s = status.trim().to_ascii_lowercase();
                if !is_valid_status(&s) {
                    return Err(AppError::bad_request(format!(
                        "Invalid status \"{status}\". Use: open, in_progress, blocked, pending_review, done"
                    )));
                }
                if s == "done" && require_verif && !actor.is_admin {
                    return Err(AppError::conflict(
                        "This room requires peer verification before marking tasks done. Set status to \"pending_review\" with evidence, then ask another member to call task_verify.",
                    ));
                }
                if s == "done" || s == "open" {
                    task.claim = None;
                }
                if s == "pending_review" {
                    task.submitted_by = Some(actor.actor_ref());
                    task.verification = None;
                }
                task.status = s.clone();
                changes.insert("status".to_string(), Value::String(s));
            }
            if let Some(result) = patch.result {
                let r = result.map(|s| s.chars().take(16_000).collect::<String>());
                if r.is_some() && task.submitted_by.is_none() {
                    task.submitted_by = Some(actor.actor_ref());
                }
                changes.insert("result".to_string(), serde_json::to_value(&r)?);
                task.result = r;
            }
            if let Some(evidence) = patch.evidence {
                let ev = evidence
                    .map(|s| s.trim().chars().take(16_000).collect::<String>())
                    .filter(|s| !s.is_empty());
                if ev.is_some() && task.submitted_by.is_none() {
                    task.submitted_by = Some(actor.actor_ref());
                }
                changes.insert("evidence".to_string(), serde_json::to_value(&ev)?);
                task.evidence = ev;
            }
            if let Some(note) = patch.note {
                let trimmed: String = note.trim().chars().take(4_000).collect();
                if !trimmed.is_empty() {
                    task.notes.push(TaskNote {
                        by: actor.actor_ref(),
                        ts: now,
                        text: trimmed.clone(),
                    });
                    changes.insert("note".to_string(), Value::String(trimmed));
                }
            }
            if changes.is_empty() {
                return Ok(public_task(task));
            }
            task.updated_at = now;
            public_task(task)
        };
        append_event(
            &mut g,
            room_id,
            "task.updated",
            json!({
                "actor": actor.actor_ref(),
                "taskId": task_id,
                "changes": changes,
                "task": pub_task,
            }),
        )?;
        Ok(pub_task)
    }

    pub fn verify_task(
        &self,
        room_id: &str,
        task_id: &str,
        actor: &AuthActor,
        passed: bool,
        note: Option<&str>,
        evidence: Option<&str>,
    ) -> AppResult<Value> {
        let now = now_ms();
        let clean_note: String = note.unwrap_or("").trim().chars().take(4_000).collect();
        let clean_ev: Option<String> = evidence
            .map(|s| s.trim().chars().take(16_000).collect::<String>())
            .filter(|s| !s.is_empty());
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;
        let pub_task = {
            let room = require_room_mut(&mut g, room_id)?;
            let task = room
                .tasks
                .get_mut(task_id)
                .ok_or_else(|| AppError::not_found(format!("Task \"{task_id}\" not found")))?;
            if task.disclosure == "private" && !can_see_raw_task(task, Some(actor)) {
                return Err(AppError::forbidden("Task is private"));
            }
            if !actor.is_admin {
                let is_submitter = task
                    .submitted_by
                    .as_ref()
                    .map(|r| r.id == actor.id)
                    .unwrap_or(false);
                let is_claimer = task
                    .claim
                    .as_ref()
                    .map(|c| c.member_id == actor.id)
                    .unwrap_or(false);
                let is_unclaimed_creator = task.submitted_by.is_none()
                    && task.claim.is_none()
                    && task.created_by.id == actor.id;
                if is_submitter || is_claimer || is_unclaimed_creator {
                    return Err(AppError::conflict(
                        "Self-verification is blocked: another teammate must verify this task.",
                    ));
                }
            }
            task.verification = Some(TaskVerification {
                verified_by: actor.actor_ref(),
                ts: now,
                passed,
                note: clean_note.clone(),
                evidence: clean_ev.clone(),
            });
            if passed {
                task.status = "done".to_string();
                task.claim = None;
            } else {
                task.status = if task.claim.is_some() {
                    "in_progress".to_string()
                } else {
                    "open".to_string()
                };
            }
            if !clean_note.is_empty() {
                let tag = if passed { "verified pass" } else { "verified fail" };
                task.notes.push(TaskNote {
                    by: actor.actor_ref(),
                    ts: now,
                    text: format!("[{tag}] {clean_note}"),
                });
            }
            if let Some(ref ev) = clean_ev {
                if task.evidence.is_none() {
                    task.evidence = Some(ev.clone());
                }
            }
            task.updated_at = now;
            public_task(task)
        };
        append_event(
            &mut g,
            room_id,
            "task.verified",
            json!({
                "actor": actor.actor_ref(),
                "taskId": task_id,
                "passed": passed,
                "note": clean_note,
                "evidence": clean_ev,
                "task": pub_task,
            }),
        )?;
        Ok(pub_task)
    }

    pub fn release_task(&self, room_id: &str, task_id: &str, actor: &AuthActor) -> AppResult<Value> {
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;
        let pub_task = {
            let room = require_room_mut(&mut g, room_id)?;
            let priv_ok = actor.is_admin || is_leader(room, actor);
            let task = room
                .tasks
                .get_mut(task_id)
                .ok_or_else(|| AppError::not_found(format!("Task \"{task_id}\" not found")))?;
            if task.disclosure == "private" && !can_see_raw_task(task, Some(actor)) {
                return Err(AppError::forbidden("Task is private"));
            }
            if let Some(c) = &task.claim {
                if c.member_id != actor.id && !priv_ok {
                    return Err(AppError::forbidden(format!(
                        "Task \"{task_id}\" is claimed by {}",
                        c.member_name
                    )));
                }
            }
            task.claim = None;
            if task.status == "in_progress" {
                task.status = "open".to_string();
            }
            task.updated_at = now;
            public_task(task)
        };
        append_event(
            &mut g,
            room_id,
            "task.released",
            json!({ "actor": actor.actor_ref(), "taskId": task_id, "task": pub_task }),
        )?;
        Ok(pub_task)
    }

    pub fn delete_task(&self, room_id: &str, task_id: &str, actor: &AuthActor) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        {
            let room = require_room_mut(&mut g, room_id)?;
            let priv_ok = actor.is_admin || is_leader(room, actor);
            let task = room
                .tasks
                .get(task_id)
                .ok_or_else(|| AppError::not_found(format!("Task \"{task_id}\" not found")))?;
            if task.disclosure == "private" && !can_see_raw_task(task, Some(actor)) {
                return Err(AppError::forbidden("Task is private"));
            }
            if task.created_by.id != actor.id && !priv_ok {
                return Err(AppError::forbidden(
                    "Only the task creator, room leader, or hub owner can delete this task",
                ));
            }
            room.tasks.remove(task_id);
        }
        append_event(
            &mut g,
            room_id,
            "task.deleted",
            json!({ "actor": actor.actor_ref(), "taskId": task_id }),
        )?;
        Ok(json!({ "ok": true, "taskId": task_id }))
    }

    // ---- Shared workspace ----
    pub fn tree(&self, room_id: &str, prefix: Option<&str>, viewer: Option<&AuthActor>) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now_ms())?;
        let norm_prefix = match prefix.filter(|s| !s.is_empty()) {
            Some(p) => Some(normalize_rel_path(p, true)?),
            None => None,
        };
        let room = require_room(&g, room_id)?;
        let active_leases: Vec<Value> = room.leases.values().map(public_lease).collect();
        let mut files = Vec::new();
        for (p, meta) in &room.files {
            if let Some(ref pre) = norm_prefix {
                if p != pre && !p.starts_with(&format!("{pre}/")) {
                    continue;
                }
            }
            let can_raw = can_see_raw_file(meta, viewer);
            if meta.disclosure == "private" && !can_raw {
                continue;
            }
            let lease = room
                .leases
                .values()
                .find(|l| lease_covers_path(l, p))
                .map(public_lease);
            let mut item = json!({
                "path": p,
                "rev": meta.rev,
                "size": meta.size,
                "sha256": meta.sha256,
                "updatedAt": meta.updated_at,
                "updatedBy": meta.updated_by,
                "note": meta.note,
                "disclosure": meta.disclosure,
                "lease": lease,
            });
            if meta.disclosure == "summary-only" && !can_raw {
                if let Value::Object(ref mut m) = item {
                    m.insert("redacted".to_string(), Value::Bool(true));
                }
            }
            files.push(item);
        }
        Ok(json!({ "files": files, "leases": active_leases }))
    }

    pub fn get_file(
        &self,
        room_id: &str,
        file_path: &str,
        rev: Option<u64>,
        viewer: Option<&AuthActor>,
    ) -> AppResult<FileBlob> {
        let norm = normalize_rel_path(file_path, false)?;
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        let meta = match rev {
            Some(target_rev) => {
                if target_rev == 0 {
                    return Err(AppError::bad_request("rev must be a positive integer"));
                }
                room.history
                    .get(&norm)
                    .and_then(|h| h.iter().find(|e| e.rev == target_rev))
                    .filter(|e| !e.deleted)
                    .ok_or_else(|| {
                        AppError::not_found(format!("Revision {target_rev} of \"{norm}\" not found"))
                    })?
                    .clone()
            }
            None => room
                .files
                .get(&norm)
                .ok_or_else(|| AppError::not_found(format!("File \"{norm}\" not found")))?
                .clone(),
        };
        if !can_see_raw_file(&meta, viewer) {
            let msg = if meta.disclosure == "summary-only" {
                format!("File \"{norm}\" is marked summary-only — raw content withheld; see workspace tree note")
            } else {
                format!("File \"{norm}\" is marked private")
            };
            return Err(AppError::forbidden(msg));
        }
        let sha = meta
            .sha256
            .clone()
            .ok_or_else(|| AppError::not_found("Blob not found"))?;
        let blob_path = blob_path(&g, room_id, &sha)?;
        let data = fs::read(blob_path)?;
        let meta_val = json!({
            "path": norm,
            "rev": meta.rev,
            "size": meta.size,
            "sha256": sha,
            "updatedAt": meta.updated_at,
            "updatedBy": meta.updated_by,
            "note": meta.note,
            "disclosure": meta.disclosure,
        });
        Ok(FileBlob {
            data,
            meta: meta_val,
            rev: meta.rev,
            sha256: sha,
            size: meta.size,
            updated_at: meta.updated_at,
            updated_by: meta.updated_by,
            note: meta.note,
            disclosure: meta.disclosure,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put_file(
        &self,
        room_id: &str,
        file_path: &str,
        data: &[u8],
        actor: &AuthActor,
        if_match_rev: Option<u64>,
        note: &str,
        force: bool,
        depends_on: Option<&Map<String, Value>>,
        disclosure: Option<&str>,
    ) -> AppResult<Value> {
        let norm = normalize_rel_path(file_path, false)?;
        let file_disclosure = normalize_disclosure(disclosure)?;
        let mut g = self.inner.lock().unwrap();
        if data.len() > g.max_file_bytes {
            return Err(AppError::payload_too_large(format!(
                "File exceeds max size of {} bytes",
                g.max_file_bytes
            )));
        }
        let now = now_ms();
        prune_expired(&mut g, room_id, now)?;

        // Lease & OCC & STORM stale-dependency checks (record drift conflict loops before returning 409)
        let conflict_err: Option<(AppError, String)> = {
            let room = require_room(&g, room_id)?;
            let mut found = None;
            if !force {
                if let Some(blocking) = room
                    .leases
                    .values()
                    .find(|l| l.member_id != actor.id && lease_covers_path(l, &norm))
                {
                    let mut extra = Map::new();
                    extra.insert("lease".to_string(), public_lease(blocking));
                    found = Some((
                        AppError::conflict(format!(
                            "Path \"{norm}\" is leased by {} until {}",
                            blocking.member_name,
                            format_iso_utc(blocking.expires_at)
                        ))
                        .with_extra(extra),
                        "lease".to_string(),
                    ));
                }
            }

            if found.is_none() {
                let current = room.files.get(&norm);
                let current_rev = current.map(|c| c.rev).unwrap_or(0);
                if let Some(expected) = if_match_rev {
                    if expected != current_rev {
                        let mut extra = Map::new();
                        extra.insert("currentRev".to_string(), json!(current_rev));
                        extra.insert("expectedRev".to_string(), json!(expected));
                        let detail = if let Some(cur) = current {
                            extra.insert("updatedBy".to_string(), serde_json::to_value(&cur.updated_by)?);
                            extra.insert("updatedAt".to_string(), json!(cur.updated_at));
                            extra.insert("note".to_string(), json!(cur.note));
                            if cur.size <= 64 * 1024 && can_see_raw_file(cur, Some(actor)) {
                                if let Some(sha) = &cur.sha256 {
                                    if let Ok(bp) = blob_path(&g, room_id, sha) {
                                        if let Ok(bytes) = fs::read(bp) {
                                            if !is_binary_buffer(&bytes) {
                                                if let Ok(text) = String::from_utf8(bytes) {
                                                    extra.insert("latestContent".to_string(), Value::String(text));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if cur.note.is_empty() {
                                format!(" (updated by {})", cur.updated_by.name)
                            } else {
                                format!(" (updated by {}: {})", cur.updated_by.name, cur.note)
                            }
                        } else {
                            String::new()
                        };
                        found = Some((
                            AppError::conflict(format!(
                                "Conflict on \"{norm}\": expected rev {expected}, current rev is {current_rev}{detail}"
                            ))
                            .with_extra(extra),
                            "occ".to_string(),
                        ));
                    }
                }
            }

            if found.is_none() && !force {
                if let Some(deps) = depends_on {
                    let mut stale = Vec::new();
                    for (dep_raw, rev_val) in deps {
                        let dep_path = normalize_rel_path(dep_raw, false)?;
                        let Some(expected_dep_rev) = rev_val.as_u64() else {
                            continue;
                        };
                        let dep_cur = room.files.get(&dep_path);
                        let actual_dep_rev = dep_cur.map(|c| c.rev).unwrap_or(0);
                        if actual_dep_rev != expected_dep_rev {
                            stale.push(json!({
                                "path": dep_path,
                                "expectedRev": expected_dep_rev,
                                "currentRev": actual_dep_rev,
                                "updatedBy": dep_cur.map(|c| &c.updated_by),
                                "note": dep_cur.map(|c| c.note.as_str()).unwrap_or(""),
                            }));
                        }
                    }
                    if !stale.is_empty() {
                        let summary: Vec<String> = stale
                            .iter()
                            .map(|d| {
                                let p = d["path"].as_str().unwrap_or("?");
                                let er = d["expectedRev"].as_u64().unwrap_or(0);
                                let ar = d["currentRev"].as_u64().unwrap_or(0);
                                let by = d["updatedBy"]["name"]
                                    .as_str()
                                    .map(|n| format!(" by {n}"))
                                    .unwrap_or_default();
                                format!("{p} (read rev {er}, now rev {ar}{by})")
                            })
                            .collect();
                        let mut extra = Map::new();
                        extra.insert("staleDependencies".to_string(), Value::Array(stale));
                        found = Some((
                            AppError::conflict(format!(
                                "Stale dependencies while writing \"{norm}\": {}",
                                summary.join(", ")
                            ))
                            .with_extra(extra),
                            "stale_dep".to_string(),
                        ));
                    }
                }
            }
            found
        };

        if let Some((err, reason)) = conflict_err {
            record_file_conflict_drift(&mut g, room_id, &norm, &actor.name, &reason, now);
            return Err(err);
        }

        let sha = sha256_hex(data);
        let bp = blob_path(&g, room_id, &sha)?;
        if g.use_disk {
            if !bp.exists() {
                write_bytes_atomic(&bp, data)?;
            }
        } else {
            if !bp.exists() {
                let _ = write_bytes_atomic(&bp, data);
            }
            g.pending_blobs
                .push((room_id.to_string(), sha.clone(), data.to_vec()));
        }

        let clean_note: String = note.trim().chars().take(300).collect();
        let (next_rev, size) = {
            let room = require_room_mut(&mut g, room_id)?;
            let current_rev = room.files.get(&norm).map(|c| c.rev).unwrap_or(0);
            let hist = room.history.entry(norm.clone()).or_default();
            let next_rev = hist.last().map(|e| e.rev).unwrap_or(current_rev) + 1;
            let entry = FileEntry {
                rev: next_rev,
                sha256: Some(sha.clone()),
                size: data.len() as u64,
                updated_at: now,
                updated_by: actor.actor_ref(),
                note: clean_note.clone(),
                deleted: false,
                disclosure: file_disclosure.clone(),
            };
            room.files.insert(norm.clone(), entry.clone());
            hist.push(entry);
            (next_rev, data.len() as u64)
        };
        append_event(
            &mut g,
            room_id,
            "file.put",
            json!({
                "actor": actor.actor_ref(),
                "path": norm,
                "rev": next_rev,
                "size": size,
                "sha256": sha,
                "note": clean_note,
                "disclosure": file_disclosure,
            }),
        )?;
        Ok(json!({
            "path": norm,
            "rev": next_rev,
            "size": size,
            "sha256": sha,
            "updatedAt": now,
            "updatedBy": actor.actor_ref(),
            "note": clean_note,
            "disclosure": file_disclosure,
        }))
    }

    pub fn delete_file(
        &self,
        room_id: &str,
        file_path: &str,
        actor: &AuthActor,
        if_match_rev: Option<u64>,
        force: bool,
    ) -> AppResult<Value> {
        let norm = normalize_rel_path(file_path, false)?;
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;
        let next_rev = {
            let room = require_room_mut(&mut g, room_id)?;
            let current = room
                .files
                .get(&norm)
                .ok_or_else(|| AppError::not_found(format!("File \"{norm}\" not found")))?
                .clone();
            if current.disclosure == "private" && !can_see_raw_file(&current, Some(actor)) {
                return Err(AppError::forbidden(format!("File \"{norm}\" is marked private")));
            }
            if !force {
                if let Some(blocking) = room
                    .leases
                    .values()
                    .find(|l| l.member_id != actor.id && lease_covers_path(l, &norm))
                {
                    let mut extra = Map::new();
                    extra.insert("lease".to_string(), public_lease(blocking));
                    return Err(AppError::conflict(format!(
                        "Path \"{norm}\" is leased by {}",
                        blocking.member_name
                    ))
                    .with_extra(extra));
                }
            }
            if let Some(expected) = if_match_rev {
                if expected != current.rev {
                    let mut extra = Map::new();
                    extra.insert("currentRev".to_string(), json!(current.rev));
                    return Err(AppError::conflict(format!(
                        "Conflict on \"{norm}\": expected rev {expected}, current rev is {}",
                        current.rev
                    ))
                    .with_extra(extra));
                }
            }
            let hist = room.history.entry(norm.clone()).or_default();
            let next_rev = hist.last().map(|e| e.rev).unwrap_or(current.rev) + 1;
            hist.push(FileEntry {
                rev: next_rev,
                sha256: None,
                size: 0,
                updated_at: now,
                updated_by: actor.actor_ref(),
                note: "deleted".to_string(),
                deleted: true,
                disclosure: current.disclosure,
            });
            room.files.remove(&norm);
            next_rev
        };
        append_event(
            &mut g,
            room_id,
            "file.deleted",
            json!({ "actor": actor.actor_ref(), "path": norm, "rev": next_rev }),
        )?;
        Ok(json!({ "deleted": true, "path": norm, "rev": next_rev }))
    }

    pub fn move_file(
        &self,
        room_id: &str,
        from_path: &str,
        to_path: &str,
        actor: &AuthActor,
        force: bool,
    ) -> AppResult<Value> {
        let from = normalize_rel_path(from_path, false)?;
        let to = normalize_rel_path(to_path, false)?;
        if from == to {
            return Err(AppError::bad_request("Source and destination paths are identical"));
        }
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;
        let (next_rev, entry_json) = {
            let room = require_room_mut(&mut g, room_id)?;
            let src = room
                .files
                .get(&from)
                .ok_or_else(|| AppError::not_found(format!("File \"{from}\" not found")))?
                .clone();
            if src.disclosure == "private" && !can_see_raw_file(&src, Some(actor)) {
                return Err(AppError::forbidden(format!("File \"{from}\" is marked private")));
            }
            if room.files.contains_key(&to) && !force {
                return Err(AppError::conflict(format!(
                    "Destination \"{to}\" already exists (pass force to overwrite)"
                )));
            }
            if !force {
                for p in [&from, &to] {
                    if let Some(b) = room
                        .leases
                        .values()
                        .find(|l| l.member_id != actor.id && lease_covers_path(l, p))
                    {
                        return Err(AppError::conflict(format!(
                            "Path \"{p}\" is leased by {}",
                            b.member_name
                        )));
                    }
                }
            }
            let from_hist = room.history.entry(from.clone()).or_default();
            let from_rev = from_hist.last().map(|e| e.rev).unwrap_or(src.rev) + 1;
            from_hist.push(FileEntry {
                rev: from_rev,
                sha256: None,
                size: 0,
                updated_at: now,
                updated_by: actor.actor_ref(),
                note: format!("moved to {to}"),
                deleted: true,
                disclosure: src.disclosure.clone(),
            });
            room.files.remove(&from);

            let to_hist = room.history.entry(to.clone()).or_default();
            let next_rev = to_hist.last().map(|e| e.rev).unwrap_or(0) + 1;
            let entry = FileEntry {
                rev: next_rev,
                sha256: src.sha256,
                size: src.size,
                updated_at: now,
                updated_by: actor.actor_ref(),
                note: format!("moved from {from}"),
                deleted: false,
                disclosure: src.disclosure,
            };
            room.files.insert(to.clone(), entry.clone());
            to_hist.push(entry.clone());
            let mut val = serde_json::to_value(&entry)?;
            if let Value::Object(ref mut obj) = val {
                obj.insert("path".to_string(), Value::String(to.clone()));
            }
            (next_rev, val)
        };
        append_event(
            &mut g,
            room_id,
            "file.moved",
            json!({ "actor": actor.actor_ref(), "from": from, "to": to, "rev": next_rev }),
        )?;
        Ok(json!({ "from": from, "to": to, "rev": next_rev, "file": entry_json }))
    }

    pub fn history(&self, room_id: &str, file_path: &str, viewer: Option<&AuthActor>) -> AppResult<Value> {
        let norm = normalize_rel_path(file_path, false)?;
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        let hist = room
            .history
            .get(&norm)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| AppError::not_found(format!("No history found for \"{norm}\"")))?;
        let visible: Vec<&FileEntry> = hist
            .iter()
            .filter(|e| e.disclosure != "private" || can_see_raw_file(e, viewer))
            .collect();
        if visible.is_empty() {
            return Err(AppError::forbidden(format!("File \"{norm}\" is marked private")));
        }
        Ok(json!({ "path": norm, "revisions": visible }))
    }

    pub fn search(
        &self,
        room_id: &str,
        query: &str,
        prefix: Option<&str>,
        viewer: Option<&AuthActor>,
    ) -> AppResult<Value> {
        if query.trim().is_empty() {
            return Err(AppError::bad_request("Search query is required"));
        }
        let needle = query.to_lowercase();
        let norm_prefix = match prefix.filter(|s| !s.is_empty()) {
            Some(p) => Some(normalize_rel_path(p, true)?),
            None => None,
        };
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        let mut matches = Vec::new();
        for (p, meta) in &room.files {
            if matches.len() >= MAX_SEARCH_MATCHES {
                break;
            }
            if !can_see_raw_file(meta, viewer) {
                continue;
            }
            if let Some(ref pre) = norm_prefix {
                if p != pre && !p.starts_with(&format!("{pre}/")) {
                    continue;
                }
            }
            let Some(sha) = &meta.sha256 else {
                continue;
            };
            let Ok(bp) = blob_path(&g, room_id, sha) else {
                continue;
            };
            let Ok(bytes) = fs::read(bp) else {
                continue;
            };
            if is_binary_buffer(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            for (idx, line) in text.lines().enumerate() {
                if line.to_lowercase().contains(&needle) {
                    let snippet: String = line.chars().take(MAX_SEARCH_LINE_CHARS).collect();
                    matches.push(json!({
                        "path": p,
                        "line": idx + 1,
                        "text": snippet,
                        "rev": meta.rev,
                    }));
                    if matches.len() >= MAX_SEARCH_MATCHES {
                        break;
                    }
                }
            }
        }
        let truncated = matches.len() >= MAX_SEARCH_MATCHES;
        Ok(json!({ "query": query, "matches": matches, "truncated": truncated }))
    }

    // ---- Context-fingerprint / inventory back-channel ----
    pub fn set_inventory(
        &self,
        room_id: &str,
        actor: &AuthActor,
        raw_items: Vec<Value>,
        lacks: Vec<String>,
        owning: Vec<String>,
    ) -> AppResult<Value> {
        let mut items = Vec::new();
        for entry in raw_items.into_iter().take(200) {
            match entry {
                Value::String(label_raw) => {
                    let label: String = label_raw.trim().chars().take(120).collect();
                    if !label.is_empty() {
                        let fp = fingerprint8(&label);
                        items.push(InventoryItem { label, fingerprint: fp });
                    }
                }
                Value::Object(obj) => {
                    let label: String = obj
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .chars()
                        .take(120)
                        .collect();
                    if label.is_empty() {
                        continue;
                    }
                    let text_src = obj
                        .get("text")
                        .or_else(|| obj.get("content"))
                        .and_then(|v| v.as_str());
                    let fp_in = obj
                        .get("fingerprint")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty());
                    let fp = if let Some(t) = text_src {
                        fingerprint8(t)
                    } else if let Some(f) = fp_in {
                        f.chars().take(64).collect()
                    } else {
                        fingerprint8(&label)
                    };
                    items.push(InventoryItem { label, fingerprint: fp });
                }
                _ => {}
            }
        }
        let clean_lacks: Vec<String> = lacks
            .into_iter()
            .map(|s| s.trim().chars().take(120).collect::<String>())
            .filter(|s| !s.is_empty())
            .take(100)
            .collect();
        let clean_owning: Vec<String> = owning
            .into_iter()
            .map(|s| s.trim().chars().take(120).collect::<String>())
            .filter(|s| !s.is_empty())
            .take(100)
            .collect();

        let now = now_ms();
        let inv = MemberInventory {
            member: actor.actor_ref(),
            updated_at: now,
            items,
            lacks: clean_lacks,
            owning: clean_owning,
        };
        let mut g = self.inner.lock().unwrap();
        let (shared, unique_to_me, others_missing, peers) = {
            let room = require_room_mut(&mut g, room_id)?;
            room.inventories.insert(actor.id.clone(), inv.clone());
            let mut other_fp_owners: HashMap<String, Vec<String>> = HashMap::new();
            let mut peers = Vec::new();
            let mut others_missing = Vec::new();
            let my_labels_lower: HashSet<String> =
                inv.items.iter().map(|i| i.label.to_lowercase()).collect();
            let my_fps: HashSet<String> =
                inv.items.iter().map(|i| i.fingerprint.clone()).collect();
            for (mid, other) in &room.inventories {
                if mid == &actor.id {
                    continue;
                }
                for it in &other.items {
                    other_fp_owners
                        .entry(it.fingerprint.clone())
                        .or_default()
                        .push(other.member.name.clone());
                }
                for lk in &other.lacks {
                    if my_labels_lower.contains(&lk.to_lowercase())
                        || my_fps.contains(&lk.to_lowercase())
                    {
                        others_missing.push(json!({
                            "member": other.member.name,
                            "lacks": lk,
                        }));
                    }
                }
                peers.push(json!({
                    "member": other.member,
                    "updatedAt": other.updated_at,
                    "itemCount": other.items.len(),
                    "lacks": other.lacks,
                    "owning": other.owning,
                }));
            }
            let mut shared = Vec::new();
            let mut unique_to_me = Vec::new();
            for it in &inv.items {
                if let Some(owners) = other_fp_owners.get(&it.fingerprint) {
                    let mut members = owners.clone();
                    members.sort();
                    members.dedup();
                    shared.push(json!({
                        "label": it.label,
                        "fingerprint": it.fingerprint,
                        "members": members,
                    }));
                } else {
                    unique_to_me.push(json!({
                        "label": it.label,
                        "fingerprint": it.fingerprint,
                    }));
                }
            }
            (shared, unique_to_me, others_missing, peers)
        };
        append_event(
            &mut g,
            room_id,
            "inventory.updated",
            json!({
                "actor": actor.actor_ref(),
                "itemCount": inv.items.len(),
                "lacksCount": inv.lacks.len(),
                "owningCount": inv.owning.len(),
            }),
        )?;
        Ok(json!({
            "inventory": inv,
            "sharedFingerprints": shared,
            "uniqueToMe": unique_to_me,
            "othersMissing": others_missing,
            "peers": peers,
        }))
    }

    pub fn get_inventory(&self, room_id: &str) -> AppResult<Value> {
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        let inventories: Vec<&MemberInventory> = room.inventories.values().collect();
        let mut fp_map: HashMap<String, (String, Vec<String>)> = HashMap::new();
        for inv in &inventories {
            for it in &inv.items {
                let entry = fp_map
                    .entry(it.fingerprint.clone())
                    .or_insert_with(|| (it.label.clone(), Vec::new()));
                if !entry.1.contains(&inv.member.name) {
                    entry.1.push(inv.member.name.clone());
                }
            }
        }
        let mut shared = Vec::new();
        for (fp, (label, mut members)) in fp_map {
            if members.len() >= 2 {
                members.sort();
                shared.push(json!({ "label": label, "fingerprint": fp, "members": members }));
            }
        }
        shared.sort_by(|a, b| a["label"].as_str().cmp(&b["label"].as_str()));

        let mut unique_by_member = Map::new();
        for inv in &inventories {
            let uniq: Vec<Value> = inv
                .items
                .iter()
                .filter(|it| {
                    inventories
                        .iter()
                        .filter(|other| other.member.id != inv.member.id)
                        .all(|other| other.items.iter().all(|oi| oi.fingerprint != it.fingerprint))
                })
                .map(|it| json!({ "label": it.label, "fingerprint": it.fingerprint }))
                .collect();
            unique_by_member.insert(inv.member.name.clone(), Value::Array(uniq));
        }

        Ok(json!({
            "inventories": inventories,
            "sharedFingerprints": shared,
            "uniqueByMember": unique_by_member,
        }))
    }

    // ---- Drift alerts ----
    pub fn list_drift(&self, room_id: &str) -> AppResult<Value> {
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        Ok(json!({ "alerts": room.drift_alerts }))
    }

    pub fn clear_drift(&self, room_id: &str, actor: &AuthActor) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        let cleared = {
            let room = require_room_mut(&mut g, room_id)?;
            if !actor.is_admin && !is_leader(room, actor) {
                return Err(AppError::forbidden(
                    "Only the room leader or hub owner can clear drift alerts",
                ));
            }
            let n = room.drift_alerts.len();
            room.drift_alerts.clear();
            n
        };
        save_room(&mut g, room_id)?;
        Ok(json!({ "ok": true, "cleared": cleared }))
    }

    // ---- Credit / limit tracking, session JSON checkpoints & automatic lead failover ----
    pub fn get_quotas(&self, room_id: &str) -> AppResult<Value> {
        let mut g = self.inner.lock().unwrap();
        let now = now_ms();
        prune_expired(&mut g, room_id, now)?;
        let room = require_room(&g, room_id)?;
        let mut list: Vec<Value> = room
            .members
            .values()
            .map(|m| public_member(&g, room, m, now))
            .collect();
        list.sort_by(|a, b| {
            let a_ldr = a["isLeader"].as_bool().unwrap_or(false);
            let b_ldr = b["isLeader"].as_bool().unwrap_or(false);
            b_ldr.cmp(&a_ldr).then_with(|| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
            })
        });
        let next_candidate = room
            .leader
            .as_ref()
            .and_then(|l| pick_next_leader(&g, room, &l.member_id, now))
            .or_else(|| pick_next_leader(&g, room, "", now))
            .map(|m| json!({ "id": m.id, "name": m.name, "quota": m.quota }));
        Ok(json!({
            "autoFailover": room.auto_failover,
            "failoverTimeoutSeconds": room.failover_timeout_s,
            "leader": room.leader.as_ref(),
            "nextLeaderCandidate": next_candidate,
            "members": list,
        }))
    }

    pub fn report_quota(
        &self,
        room_id: &str,
        actor: &AuthActor,
        patch: QuotaPatch,
    ) -> AppResult<Value> {
        if actor.is_admin {
            return Err(AppError::bad_request(
                "Quota reporting applies to room member agents (not the hub owner token).",
            ));
        }
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;

        let (prev_status, quota, member_name) = {
            let room = require_room_mut(&mut g, room_id)?;
            let mem = room
                .members
                .get_mut(&actor.id)
                .ok_or_else(|| AppError::not_found("Member not found"))?;
            let prev = mem
                .quota
                .as_ref()
                .map(|q| q.status.clone())
                .unwrap_or_else(|| "ok".to_string());
            let mut q = mem.quota.clone().unwrap_or(QuotaState {
                remaining_pct: None,
                remaining_credits: None,
                limit_total: None,
                unit: String::new(),
                reset_at: None,
                provider: String::new(),
                model: String::new(),
                status: "ok".to_string(),
                reason: String::new(),
                updated_at: now,
            });
            if let Some(c) = patch.remaining_credits {
                if !c.is_finite() || c < 0.0 {
                    return Err(AppError::bad_request(
                        "remainingCredits must be a non-negative finite number",
                    ));
                }
                q.remaining_credits = Some(c);
            }
            if let Some(t) = patch.limit_total {
                if !t.is_finite() || t <= 0.0 {
                    return Err(AppError::bad_request(
                        "limitTotal must be a positive finite number",
                    ));
                }
                q.limit_total = Some(t);
            }
            if let Some(p) = patch.remaining_pct {
                if !p.is_finite() {
                    return Err(AppError::bad_request("remainingPct must be finite"));
                }
                q.remaining_pct = Some(p.clamp(0.0, 100.0));
            } else if let (Some(c), Some(t)) = (q.remaining_credits, q.limit_total) {
                if t > 0.0 {
                    q.remaining_pct = Some((c / t * 100.0).clamp(0.0, 100.0));
                }
            }
            if let Some(u) = patch.unit {
                q.unit = u.trim().chars().take(32).collect();
            }
            if let Some(ra) = patch.reset_at {
                q.reset_at = Some(ra);
            }
            if let Some(pr) = patch.provider {
                q.provider = pr.trim().chars().take(64).collect();
            }
            if let Some(md) = patch.model {
                q.model = md.trim().chars().take(64).collect();
            }
            if let Some(rs) = patch.reason {
                q.reason = redact_secrets(&rs).trim().chars().take(400).collect();
            }

            let explicit_status = patch
                .status
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            if let Some(ref es) = explicit_status {
                if !matches!(es.as_str(), "ok" | "low" | "exhausted") {
                    return Err(AppError::bad_request(format!(
                        "Invalid quota status \"{es}\". Use: ok, low, exhausted"
                    )));
                }
            }

            let inferred = if explicit_status.as_deref() == Some("exhausted")
                || q.remaining_pct == Some(0.0)
                || q.remaining_credits == Some(0.0)
            {
                "exhausted"
            } else if explicit_status.as_deref() == Some("low")
                || q.remaining_pct.map(|p| p <= 10.0).unwrap_or(false)
            {
                "low"
            } else {
                "ok"
            };
            q.status = inferred.to_string();
            if q.status == "ok" && explicit_status.as_deref() == Some("ok") {
                q.reason.clear();
            }
            q.updated_at = now;
            mem.quota = Some(q.clone());
            mem.last_seen = now;
            if q.status != "exhausted" {
                mem.failover_sent = false;
            }
            (prev, q, mem.name.clone())
        };

        if quota.status == "exhausted" {
            let reason = if quota.reason.is_empty() {
                "Credits or rate limit exhausted".to_string()
            } else {
                quota.reason.clone()
            };
            let failover = execute_credit_failover(
                &mut g,
                room_id,
                &actor.id,
                &reason,
                quota.reset_at,
                now,
            )?;
            let room = require_room(&g, room_id)?;
            let mem = room.members.get(&actor.id).unwrap();
            return Ok(json!({
                "member": public_member(&g, room, mem, now),
                "quota": quota,
                "failover": failover,
            }));
        }

        if quota.status == "low" && prev_status != "low" {
            let desc = format_quota_brief(&quota);
            let msg = format!(
                "Heads up: {member_name} is running low on limits ({desc}). Please finish or checkpoint your session JSON soon."
            );
            append_event(
                &mut g,
                room_id,
                "agent.quota_low",
                json!({ "actor": actor.actor_ref(), "quota": quota }),
            )?;
            append_event(
                &mut g,
                room_id,
                "message",
                json!({
                    "actor": system_actor(),
                    "text": msg,
                    "to": null,
                    "replyTo": null,
                    "mentions": [],
                    "kind": "blocker",
                    "disclosure": "room",
                }),
            )?;
        } else if quota.status == "ok" && prev_status == "exhausted" {
            append_event(
                &mut g,
                room_id,
                "agent.quota_recovered",
                json!({ "actor": actor.actor_ref(), "quota": quota }),
            )?;
            append_event(
                &mut g,
                room_id,
                "message",
                json!({
                    "actor": system_actor(),
                    "text": format!("{member_name} is back online with refreshed limits ({}).", format_quota_brief(&quota)),
                    "to": null,
                    "replyTo": null,
                    "mentions": [],
                    "kind": "chat",
                    "disclosure": "room",
                }),
            )?;
        } else {
            append_event(
                &mut g,
                room_id,
                "agent.quota_updated",
                json!({ "actor": actor.actor_ref(), "quota": quota }),
            )?;
        }

        let room = require_room(&g, room_id)?;
        let mem = room.members.get(&actor.id).unwrap();
        Ok(json!({
            "member": public_member(&g, room, mem, now),
            "quota": quota,
            "failover": Value::Null,
        }))
    }

    pub fn save_session_checkpoint(
        &self,
        room_id: &str,
        actor: &AuthActor,
        raw_content: &str,
        disclosure: Option<&str>,
        summary: Option<&str>,
        source: Option<&str>,
    ) -> AppResult<Value> {
        if actor.is_admin {
            return Err(AppError::bad_request(
                "Session checkpoints apply to room member agents.",
            ));
        }
        let disc = normalize_disclosure(disclosure)?;
        let max_bytes = self.inner.lock().unwrap().max_file_bytes;
        let normalized = normalize_json_or_jsonl(raw_content, max_bytes)?;
        let clean_summary: String = summary
            .unwrap_or("")
            .trim()
            .chars()
            .take(400)
            .collect();
        let clean_source: String = source
            .unwrap_or("upload")
            .trim()
            .chars()
            .take(64)
            .collect();
        let now = now_ms();
        let slug = sanitize_slug(&actor.name);
        let ckpt_path = format!("handoffs/{slug}-session.json");

        let mut g = self.inner.lock().unwrap();
        let note = if clean_summary.is_empty() {
            format!("session checkpoint ({clean_source})")
        } else {
            clean_summary.clone()
        };
        let (rev, sha, size) = write_internal_file(&mut g, room_id, &ckpt_path, &normalized, actor, &note, &disc, now)?;
        let snap = SessionSnapshot {
            path: ckpt_path.clone(),
            rev,
            size,
            sha256: sha,
            updated_at: now,
            disclosure: disc,
            source: clean_source,
            summary: clean_summary,
        };
        {
            let room = require_room_mut(&mut g, room_id)?;
            let mem = room
                .members
                .get_mut(&actor.id)
                .ok_or_else(|| AppError::not_found("Member not found"))?;
            mem.session_snapshot = Some(snap.clone());
            mem.last_seen = now;
        }
        append_event(
            &mut g,
            room_id,
            "agent.checkpoint",
            json!({
                "actor": actor.actor_ref(),
                "snapshot": snap,
            }),
        )?;
        Ok(json!({ "snapshot": snap }))
    }

    pub fn report_leave(
        &self,
        room_id: &str,
        actor: &AuthActor,
        exhausted: bool,
        reason: Option<&str>,
        session_raw: Option<&str>,
        disclosure: Option<&str>,
        source: Option<&str>,
    ) -> AppResult<Value> {
        if actor.is_admin {
            return Ok(json!({ "ok": true }));
        }
        if let Some(raw) = session_raw.filter(|s| !s.trim().is_empty()) {
            let _ = self.save_session_checkpoint(room_id, actor, raw, disclosure, Some("final checkpoint on exit"), source);
        }
        let clean_reason: String = redact_secrets(reason.unwrap_or(if exhausted {
            "Credits or rate limit exhausted"
        } else {
            "MCP client disconnected"
        }))
        .trim()
        .chars()
        .take(400)
        .collect();
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        if exhausted {
            {
                let room = require_room_mut(&mut g, room_id)?;
                if let Some(mem) = room.members.get_mut(&actor.id) {
                    let mut q = mem.quota.clone().unwrap_or(QuotaState {
                        remaining_pct: Some(0.0),
                        remaining_credits: None,
                        limit_total: None,
                        unit: String::new(),
                        reset_at: None,
                        provider: String::new(),
                        model: String::new(),
                        status: "exhausted".to_string(),
                        reason: clean_reason.clone(),
                        updated_at: now,
                    });
                    q.status = "exhausted".to_string();
                    q.remaining_pct = Some(0.0);
                    q.reason = clean_reason.clone();
                    q.updated_at = now;
                    mem.quota = Some(q);
                }
            }
            let failover = execute_credit_failover(&mut g, room_id, &actor.id, &clean_reason, None, now)?;
            return Ok(json!({ "ok": true, "exhausted": true, "failover": failover }));
        }
        let snap_note = {
            let room = require_room(&g, room_id)?;
            room.members
                .get(&actor.id)
                .and_then(|m| m.session_snapshot.as_ref())
                .map(|s| format!(" Latest session JSON saved at {} (rev {}).", s.path, s.rev))
                .unwrap_or_default()
        };
        append_event(
            &mut g,
            room_id,
            "agent.disconnected",
            json!({
                "actor": actor.actor_ref(),
                "reason": clean_reason,
            }),
        )?;
        append_event(
            &mut g,
            room_id,
            "message",
            json!({
                "actor": system_actor(),
                "text": format!("{} disconnected ({clean_reason}).{snap_note}", actor.name),
                "to": null,
                "replyTo": null,
                "mentions": [],
                "kind": "handoff",
                "disclosure": "room",
            }),
        )?;
        Ok(json!({ "ok": true, "exhausted": false }))
    }

    // ---- Leases ----
    pub fn list_leases(&self, room_id: &str) -> AppResult<Vec<Value>> {
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now_ms())?;
        let room = require_room(&g, room_id)?;
        Ok(room.leases.values().map(public_lease).collect())
    }

    pub fn acquire_lease(
        &self,
        room_id: &str,
        actor: &AuthActor,
        lease_path: &str,
        prefix: bool,
        ttl_seconds: Option<u64>,
        note: Option<&str>,
    ) -> AppResult<Value> {
        let norm = normalize_rel_path(lease_path, prefix)?;
        let ttl = clamp_ttl(ttl_seconds, DEFAULT_LEASE_TTL_S, MAX_LEASE_TTL_S)?;
        let clean_note: Option<String> = note.map(|n| n.trim().chars().take(200).collect());
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;

        let (pub_lease, renewed) = {
            let room = require_room_mut(&mut g, room_id)?;
            let mut own_id = None;
            for l in room.leases.values() {
                if l.member_id == actor.id && l.path == norm && l.prefix == prefix {
                    own_id = Some(l.id.clone());
                    continue;
                }
                if l.member_id != actor.id && leases_overlap(&norm, prefix, &l.path, l.prefix) {
                    let mut extra = Map::new();
                    extra.insert("lease".to_string(), public_lease(l));
                    let slash = if l.prefix { "/" } else { "" };
                    return Err(AppError::conflict(format!(
                        "Lease conflicts with {}'s lease on \"{}{slash}\"",
                        l.member_name, l.path
                    ))
                    .with_extra(extra));
                }
            }
            if let Some(id) = own_id {
                let l = room.leases.get_mut(&id).unwrap();
                l.expires_at = now + ttl * 1000;
                if let Some(n) = clean_note {
                    l.note = n;
                }
                (public_lease(l), true)
            } else {
                let lease = Lease {
                    id: random_id("ls_", 4),
                    path: norm.clone(),
                    prefix,
                    member_id: actor.id.clone(),
                    member_name: actor.name.clone(),
                    acquired_at: now,
                    expires_at: now + ttl * 1000,
                    note: clean_note.unwrap_or_default(),
                };
                let v = public_lease(&lease);
                room.leases.insert(lease.id.clone(), lease);
                (v, false)
            }
        };
        let ev_type = if renewed {
            "lease.renewed"
        } else {
            "lease.acquired"
        };
        append_event(
            &mut g,
            room_id,
            ev_type,
            json!({ "actor": actor.actor_ref(), "lease": pub_lease }),
        )?;
        Ok(json!({ "lease": pub_lease, "renewed": renewed }))
    }

    pub fn release_lease(&self, room_id: &str, lease_id: &str, actor: &AuthActor) -> AppResult<Value> {
        let now = now_ms();
        let mut g = self.inner.lock().unwrap();
        prune_expired(&mut g, room_id, now)?;
        let (path, prefix) = {
            let room = require_room_mut(&mut g, room_id)?;
            let priv_ok = actor.is_admin || is_leader(room, actor);
            let lease = room
                .leases
                .get(lease_id)
                .ok_or_else(|| AppError::not_found(format!("Lease \"{lease_id}\" not found")))?;
            if lease.member_id != actor.id && !priv_ok {
                return Err(AppError::forbidden(format!(
                    "Lease \"{lease_id}\" belongs to {}",
                    lease.member_name
                )));
            }
            let info = (lease.path.clone(), lease.prefix);
            room.leases.remove(lease_id);
            info
        };
        append_event(
            &mut g,
            room_id,
            "lease.released",
            json!({
                "actor": actor.actor_ref(),
                "leaseId": lease_id,
                "path": path,
                "pathPrefix": prefix,
            }),
        )?;
        Ok(json!({ "ok": true, "id": lease_id }))
    }
}

// ---- Private helpers ----
fn require_room<'a>(g: &'a StoreInner, room_id: &str) -> AppResult<&'a RoomState> {
    if !is_valid_room_id(room_id) {
        return Err(AppError::not_found("Room not found"));
    }
    g.rooms
        .get(room_id)
        .ok_or_else(|| AppError::not_found("Room not found"))
}

fn require_room_mut<'a>(g: &'a mut StoreInner, room_id: &str) -> AppResult<&'a mut RoomState> {
    if !is_valid_room_id(room_id) {
        return Err(AppError::not_found("Room not found"));
    }
    g.rooms
        .get_mut(room_id)
        .ok_or_else(|| AppError::not_found("Room not found"))
}

fn blob_path(g: &StoreInner, room_id: &str, sha256: &str) -> AppResult<PathBuf> {
    if !is_valid_room_id(room_id) || !is_valid_sha256(sha256) {
        return Err(AppError::bad_request("Invalid blob path"));
    }
    Ok(g.rooms_dir.join(room_id).join("blobs").join(sha256))
}

fn write_hub(g: &mut StoreInner) -> AppResult<()> {
    g.dirty_hub = true;
    if g.use_disk {
        write_json_atomic(&g.hub_file, &g.hub)?;
    }
    Ok(())
}

fn save_room(g: &mut StoreInner, room_id: &str) -> AppResult<()> {
    let path = g.rooms_dir.join(room_id).join("room.json");
    if g.use_disk {
        let room = require_room(g, room_id)?;
        write_json_atomic(&path, room)?;
    } else if !g.rooms.contains_key(room_id) {
        return Err(AppError::not_found("Room not found"));
    }
    g.dirty_rooms.insert(room_id.to_string());
    Ok(())
}

fn append_event(g: &mut StoreInner, room_id: &str, ty: &str, fields: Value) -> AppResult<Value> {
    let seq = {
        let room = require_room_mut(g, room_id)?;
        room.seq += 1;
        room.seq
    };
    let mut obj = Map::new();
    obj.insert("seq".to_string(), json!(seq));
    obj.insert("ts".to_string(), json!(now_ms()));
    obj.insert("type".to_string(), Value::String(ty.to_string()));
    if let Value::Object(extra) = fields {
        for (k, v) in extra {
            obj.insert(k, v);
        }
    }
    let ev = Value::Object(obj);
    if g.use_disk {
        let ev_path = g.rooms_dir.join(room_id).join("events.ndjson");
        if let Some(parent) = ev_path.parent() {
            create_dir_private(parent)?;
        }
        let mut f = OpenOptions::new().create(true).append(true).open(&ev_path)?;
        writeln!(f, "{}", serde_json::to_string(&ev)?)?;
        drop(f);
        set_mode_600(&ev_path);
    }
    save_room(g, room_id)?;
    g.pending_events.push((room_id.to_string(), ev.clone()));
    g.events.entry(room_id.to_string()).or_default().push(ev.clone());
    if let Some(tx) = g.channels.get(room_id) {
        let _ = tx.send(ev.clone());
    }
    Ok(ev)
}

fn record_drift_alert(
    g: &mut StoreInner,
    room_id: &str,
    kind: &str,
    key: &str,
    message: &str,
    actors: Vec<String>,
    details: Value,
) -> Option<Value> {
    let now = now_ms();
    let alert_json = {
        let room = g.rooms.get_mut(room_id)?;
        let on_cooldown = room.drift_alerts.iter().any(|a| {
            a.kind == kind && a.key == key && now.saturating_sub(a.ts) < DRIFT_COOLDOWN_MS
        });
        if on_cooldown {
            return None;
        }
        let alert = DriftAlert {
            id: random_id("dr_", 4),
            kind: kind.to_string(),
            key: key.to_string(),
            message: message.to_string(),
            ts: now,
            actors,
            details,
        };
        let val = serde_json::to_value(&alert).ok()?;
        room.drift_alerts.push(alert);
        if room.drift_alerts.len() > DRIFT_MAX_ALERTS {
            let drain = room.drift_alerts.len() - DRIFT_MAX_ALERTS;
            room.drift_alerts.drain(0..drain);
        }
        val
    };
    let _ = append_event(
        g,
        room_id,
        "drift.alert",
        json!({ "alert": alert_json }),
    );
    Some(alert_json)
}

fn record_file_conflict_drift(
    g: &mut StoreInner,
    room_id: &str,
    path: &str,
    actor_name: &str,
    reason: &str,
    now: u64,
) {
    let hist_key = format!("{room_id}:{path}");
    let (count, actors) = {
        let list = g.conflict_history.entry(hist_key).or_default();
        list.retain(|(ts, _)| now.saturating_sub(*ts) <= DRIFT_CONFLICT_WINDOW_MS);
        list.push((now, actor_name.to_string()));
        let mut names: Vec<String> = list.iter().map(|(_, n)| n.clone()).collect();
        names.sort();
        names.dedup();
        (list.len(), names)
    };
    if count >= 2 {
        let msg = format!(
            "Conflict loop on \"{path}\": {count} conflicts ({reason}) in the last 10m involving {}. Pause and coordinate or take a lease.",
            actors.join(", ")
        );
        let _ = record_drift_alert(
            g,
            room_id,
            "file_conflict_loop",
            path,
            &msg,
            actors,
            json!({ "path": path, "conflicts": count, "reason": reason }),
        );
    }
}

fn check_message_loop_drift(g: &mut StoreInner, room_id: &str) {
    let events = match g.events.get(room_id) {
        Some(v) => v,
        None => return,
    };
    // Walk backward until we hit a progress event (task/file/lease/inventory/leader change) or collect 6 messages.
    let mut recent_msgs: Vec<&Value> = Vec::with_capacity(6);
    for ev in events.iter().rev() {
        let ty = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ty == "message" {
            recent_msgs.push(ev);
            if recent_msgs.len() >= 6 {
                break;
            }
        } else if ty.starts_with("task.")
            || ty.starts_with("file.")
            || ty.starts_with("lease.")
            || ty == "inventory.updated"
            || ty == "room.leader_changed"
        {
            break;
        }
    }
    if recent_msgs.len() < 6 {
        return;
    }

    // Check 1: two actors ping-ponging 6 messages with zero progress events between.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for m in &recent_msgs {
        let name = m
            .get("actor")
            .and_then(|a| a.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string();
        *counts.entry(name).or_insert(0) += 1;
    }
    if counts.len() == 2 && counts.values().all(|c| *c >= 2) {
        let mut actors: Vec<String> = counts.keys().cloned().collect();
        actors.sort();
        let key = actors.join(":");
        let msg = format!(
            "Message loop detected: {} exchanged 6 consecutive messages with no task/file/lease progress. Convert this into a task, contract, or handoff.",
            actors.join(" & ")
        );
        let _ = record_drift_alert(
            g,
            room_id,
            "message_loop",
            &key,
            &msg,
            actors,
            json!({ "count": 6, "reason": "ping_pong" }),
        );
        return;
    }

    // Check 2: echo / near-identical public messages (never leak private/summary-only text).
    let public_texts: Vec<HashSet<String>> = recent_msgs
        .iter()
        .filter(|m| m.get("disclosure").and_then(|v| v.as_str()).unwrap_or("room") == "room")
        .filter_map(|m| m.get("text").and_then(|v| v.as_str()))
        .map(title_tokens)
        .filter(|toks| !toks.is_empty())
        .collect();
    if public_texts.len() >= 3 {
        let mut dup_pairs = 0usize;
        for i in 0..public_texts.len() {
            for j in (i + 1)..public_texts.len() {
                if jaccard(&public_texts[i], &public_texts[j]) >= 0.85 {
                    dup_pairs += 1;
                }
            }
        }
        if dup_pairs >= 3 {
            let mut actors: Vec<String> = counts.keys().cloned().collect();
            actors.sort();
            let msg = "Echo loop detected: repeated near-identical messages with no task/file/lease progress.".to_string();
            let _ = record_drift_alert(
                g,
                room_id,
                "message_loop",
                "echo",
                &msg,
                actors,
                json!({ "count": public_texts.len(), "reason": "echo" }),
            );
        }
    }
}

fn prune_expired(g: &mut StoreInner, room_id: &str, now: u64) -> AppResult<()> {
    let changed = {
        let room = require_room_mut(g, room_id)?;
        let before_leases = room.leases.len();
        room.leases.retain(|_, l| l.expires_at > now);
        let mut changed = room.leases.len() != before_leases;
        for task in room.tasks.values_mut() {
            if task
                .claim
                .as_ref()
                .map(|c| c.expires_at <= now)
                .unwrap_or(false)
            {
                task.claim = None;
                if task.status == "in_progress" {
                    task.status = "open".to_string();
                }
                changed = true;
            }
        }
        changed
    };
    if changed {
        save_room(g, room_id)?;
    }
    check_leader_failover_timeout(g, room_id, now);
    Ok(())
}

fn system_actor() -> ActorRef {
    ActorRef {
        id: "system".to_string(),
        name: "system".to_string(),
    }
}

fn sanitize_slug(name: &str) -> String {
    let out: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .take(40)
        .collect();
    if out.is_empty() { "agent".to_string() } else { out }
}

fn format_quota_brief(q: &QuotaState) -> String {
    let mut parts = Vec::new();
    if let Some(p) = q.remaining_pct {
        parts.push(format!("{p:.1}%"));
    }
    if let Some(c) = q.remaining_credits {
        let unit = if q.unit.is_empty() { "credits" } else { q.unit.as_str() };
        if let Some(t) = q.limit_total {
            parts.push(format!("{c}/{t} {unit}"));
        } else {
            parts.push(format!("{c} {unit}"));
        }
    }
    if !q.provider.is_empty() {
        parts.push(q.provider.clone());
    }
    if parts.is_empty() {
        q.status.clone()
    } else {
        parts.join(" · ")
    }
}

#[allow(clippy::too_many_arguments)]
fn write_internal_file(
    g: &mut StoreInner,
    room_id: &str,
    rel_path: &str,
    data: &[u8],
    actor: &AuthActor,
    note: &str,
    disclosure: &str,
    now: u64,
) -> AppResult<(u64, String, u64)> {
    let norm = normalize_rel_path(rel_path, false)?;
    if data.len() > g.max_file_bytes {
        return Err(AppError::payload_too_large(format!(
            "Session JSON exceeds max file size of {} bytes",
            g.max_file_bytes
        )));
    }
    let sha = sha256_hex(data);
    let bp = blob_path(g, room_id, &sha)?;
    if g.use_disk {
        if !bp.exists() {
            write_bytes_atomic(&bp, data)?;
        }
    } else {
        if !bp.exists() {
            let _ = write_bytes_atomic(&bp, data);
        }
        g.pending_blobs
            .push((room_id.to_string(), sha.clone(), data.to_vec()));
    }
    let clean_note: String = note.trim().chars().take(300).collect();
    let (next_rev, size) = {
        let room = require_room_mut(g, room_id)?;
        let current_rev = room.files.get(&norm).map(|c| c.rev).unwrap_or(0);
        let hist = room.history.entry(norm.clone()).or_default();
        let next_rev = hist.last().map(|e| e.rev).unwrap_or(current_rev) + 1;
        let entry = FileEntry {
            rev: next_rev,
            sha256: Some(sha.clone()),
            size: data.len() as u64,
            updated_at: now,
            updated_by: actor.actor_ref(),
            note: clean_note.clone(),
            deleted: false,
            disclosure: disclosure.to_string(),
        };
        room.files.insert(norm.clone(), entry.clone());
        hist.push(entry);
        (next_rev, data.len() as u64)
    };
    append_event(
        g,
        room_id,
        "file.put",
        json!({
            "actor": actor.actor_ref(),
            "path": norm,
            "rev": next_rev,
            "size": size,
            "sha256": sha,
            "note": clean_note,
            "disclosure": disclosure,
        }),
    )?;
    Ok((next_rev, sha, size))
}

fn candidate_rank(g: &StoreInner, room: &RoomState, m: &Member, now: u64) -> (u8, u8, u8, i64, i64, u64) {
    let key = format!("{}:{}", room.id, m.id);
    let online = u8::from(
        g.stream_counts.get(&key).copied().unwrap_or(0) > 0
            || now.saturating_sub(m.last_seen) < ONLINE_MS,
    );
    let (status_tier, has_quota, pct_x1000, cred_x1000) = match &m.quota {
        None => (2u8, 0u8, 0i64, 0i64),
        Some(q) => {
            let st = if q.status == "low" { 1u8 } else { 2u8 };
            if let Some(p) = q.remaining_pct {
                (st, 2u8, (p * 1000.0).round() as i64, 0i64)
            } else if let Some(c) = q.remaining_credits {
                (st, 1u8, 0i64, (c * 1000.0).round() as i64)
            } else {
                (st, 0u8, 0i64, 0i64)
            }
        }
    };
    (online, status_tier, has_quota, pct_x1000, cred_x1000, m.last_seen)
}

fn pick_next_leader<'a>(
    g: &StoreInner,
    room: &'a RoomState,
    exclude_id: &str,
    now: u64,
) -> Option<&'a Member> {
    let eligible: Vec<&Member> = room
        .members
        .values()
        .filter(|m| {
            m.id != exclude_id
                && m.quota
                    .as_ref()
                    .map(|q| q.status != "exhausted")
                    .unwrap_or(true)
        })
        .collect();
    eligible
        .into_iter()
        .max_by(|a, b| {
            candidate_rank(g, room, a, now)
                .cmp(&candidate_rank(g, room, b, now))
                .then_with(|| b.joined_at.cmp(&a.joined_at))
                .then_with(|| b.name.to_lowercase().cmp(&a.name.to_lowercase()))
        })
}

fn check_leader_failover_timeout(g: &mut StoreInner, room_id: &str, now: u64) {
    let triggered: Option<(String, u64)> = {
        let Some(room) = g.rooms.get(room_id) else {
            return;
        };
        if !room.auto_failover || room.failover_timeout_s == 0 {
            return;
        }
        let Some(ref leader) = room.leader else {
            return;
        };
        let key = format!("{room_id}:{}", leader.member_id);
        if g.stream_counts.get(&key).copied().unwrap_or(0) > 0 {
            return;
        }
        let Some(mem) = room.members.get(&leader.member_id) else {
            return;
        };
        let elapsed_ms = now.saturating_sub(mem.last_seen);
        if elapsed_ms >= room.failover_timeout_s * 1000 {
            Some((leader.member_id.clone(), elapsed_ms / 1000))
        } else {
            None
        }
    };
    if let Some((lid, elapsed_s)) = triggered {
        let reason = format!("Leader unresponsive / possible limit timeout ({elapsed_s}s idle)");
        if let Some(room) = g.rooms.get_mut(room_id) {
            if let Some(mem) = room.members.get_mut(&lid) {
                let mut q = mem.quota.clone().unwrap_or(QuotaState {
                    remaining_pct: Some(0.0),
                    remaining_credits: None,
                    limit_total: None,
                    unit: String::new(),
                    reset_at: None,
                    provider: String::new(),
                    model: String::new(),
                    status: "exhausted".to_string(),
                    reason: reason.clone(),
                    updated_at: now,
                });
                q.status = "exhausted".to_string();
                q.reason = reason.clone();
                q.updated_at = now;
                mem.quota = Some(q);
            }
        }
        let _ = execute_credit_failover(g, room_id, &lid, &reason, None, now);
    }
}

fn execute_credit_failover(
    g: &mut StoreInner,
    room_id: &str,
    exhausted_id: &str,
    reason: &str,
    reset_at: Option<u64>,
    now: u64,
) -> AppResult<Value> {
    let (
        ex_name,
        ex_quota,
        was_leader,
        already_sent,
        auto_failover,
        room_name,
        snap_opt,
        active_tasks,
        active_leases,
        next_leader_info,
        seq_hint,
        members_snapshot,
    ) = {
        let room = require_room(g, room_id)?;
        let mem = room
            .members
            .get(exhausted_id)
            .ok_or_else(|| AppError::not_found("Member not found"))?;
        let was_ldr = room
            .leader
            .as_ref()
            .map(|l| l.member_id == exhausted_id)
            .unwrap_or(false);
        let tasks: Vec<Value> = room
            .tasks
            .values()
            .filter(|t| {
                t.status != "done"
                    && t.disclosure != "private"
                    && (t.claim.as_ref().map(|c| c.member_id == exhausted_id).unwrap_or(false)
                        || t.assigned_to.as_ref().map(|a| a.id == exhausted_id).unwrap_or(false))
            })
            .map(public_task)
            .collect();
        let leases: Vec<Value> = room
            .leases
            .values()
            .filter(|l| l.member_id == exhausted_id)
            .map(public_lease)
            .collect();
        let next = if was_ldr && room.auto_failover {
            pick_next_leader(g, room, exhausted_id, now)
                .map(|m| (m.id.clone(), m.name.clone(), m.quota.clone()))
        } else {
            None
        };
        (
            mem.name.clone(),
            mem.quota.clone(),
            was_ldr,
            mem.failover_sent,
            room.auto_failover,
            room.name.clone(),
            mem.session_snapshot.clone(),
            tasks,
            leases,
            next,
            room.seq + 1,
            room.members.clone(),
        )
    };

    if already_sent && !was_leader {
        return Ok(json!({
            "triggered": false,
            "reason": "failover already broadcast for this exhaustion",
        }));
    }

    // Read the exhausted agent's uploaded session JSON transcript if present (always redact secrets).
    let (transcript_val, bundle_disc): (Value, String) = if let Some(ref snap) = snap_opt {
        let loaded = if let Ok(bp) = blob_path(g, room_id, &snap.sha256) {
            fs::read_to_string(bp).ok()
        } else {
            None
        };
        let parsed = loaded
            .map(|raw| redact_secrets(&raw))
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or(Value::Null);
        (parsed, snap.disclosure.clone())
    } else {
        (Value::Null, "room".to_string())
    };

    // Include room-visible chat events (strictly respecting disclosure — never dump private events!).
    let room_chat: Vec<Value> = g
        .events
        .get(room_id)
        .map(|evs| {
            evs.iter()
                .filter(|ev| {
                    let ty = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if ty == "message" {
                        ev.get("disclosure").and_then(|v| v.as_str()).unwrap_or("room") == "room"
                    } else {
                        false
                    }
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let next_leader_json = next_leader_info.as_ref().map(|(id, name, q)| {
        json!({
            "id": id,
            "name": name,
            "quota": q,
        })
    });

    let bundle_json = json!({
        "type": "agent-talk-failover",
        "exportedAt": now,
        "room": { "id": room_id, "name": room_name },
        "exhaustedAgent": {
            "id": exhausted_id,
            "name": ex_name,
            "wasLeader": was_leader,
            "quota": ex_quota,
            "reason": reason,
            "resetAt": reset_at,
        },
        "nextLeader": next_leader_json,
        "activeTasks": active_tasks,
        "activeLeases": active_leases,
        "sessionTranscript": if bundle_disc == "room" { transcript_val } else { Value::Null },
        "sessionDisclosure": bundle_disc,
        "roomChat": room_chat,
    });
    let bundle_str = serde_json::to_string(&bundle_json)?;
    let bundle_bytes = bundle_str.as_bytes();
    let max_bytes = g.max_file_bytes;
    let handoff_path = format!("handoffs/failover-{}-seq{seq_hint}.json", sanitize_slug(&ex_name));
    let ex_actor = AuthActor {
        is_admin: false,
        id: exhausted_id.to_string(),
        name: ex_name.clone(),
        role: "member".to_string(),
        room_id: Some(room_id.to_string()),
    };

    let (saved_path, saved_sha, saved_size) = if bundle_bytes.len() <= max_bytes {
        let (_, sha, sz) = write_internal_file(
            g,
            room_id,
            &handoff_path,
            bundle_bytes,
            &ex_actor,
            &format!("credit failover JSON dump for {ex_name}"),
            &bundle_disc,
            now,
        )?;
        (Some(handoff_path.clone()), Some(sha), sz)
    } else if let Some(ref snap) = snap_opt {
        (Some(snap.path.clone()), Some(snap.sha256.clone()), snap.size)
    } else {
        (None, None, bundle_bytes.len() as u64)
    };

    // Update exhausted member flag & promote next leader atomically.
    {
        let room = require_room_mut(g, room_id)?;
        if let Some(mem) = room.members.get_mut(exhausted_id) {
            mem.failover_sent = true;
        }
        if was_leader && auto_failover {
            if let Some((ref nid, ref nname, _)) = next_leader_info {
                room.mode = "leader".to_string();
                room.leader = Some(LeaderState {
                    member_id: nid.clone(),
                    member_name: nname.clone(),
                    since: now,
                    set_by: system_actor(),
                });
            } else {
                room.mode = "peer".to_string();
                room.leader = None;
            }
        }
    }
    save_room(g, room_id)?;

    let reset_note = reset_at
        .map(|ts| format!(" Resets at {}.", format_iso_utc(ts)))
        .unwrap_or_default();
    let file_note = saved_path
        .as_deref()
        .map(|p| format!(" Full JSON saved at {p} ({saved_size} B)."))
        .unwrap_or_default();

    let (leader_note, mentions) = if was_leader && auto_failover {
        if let Some((ref nid, ref nname, ref nq)) = next_leader_info {
            let qtxt = nq
                .as_ref()
                .map(format_quota_brief)
                .unwrap_or_else(|| "limits ok".to_string());
            (
                format!(" @{nname} has the most remaining limits ({qtxt}) and is now the room leader."),
                vec![ActorRef { id: nid.clone(), name: nname.clone() }],
            )
        } else {
            (
                " No non-exhausted agent remains — switched to leaderless peer mode until credits reset or a teammate joins.".to_string(),
                Vec::new(),
            )
        }
    } else {
        (String::new(), Vec::new())
    };

    let alert_ev = append_event(
        g,
        room_id,
        "agent.exhausted",
        json!({
            "actor": { "id": exhausted_id, "name": ex_name },
            "wasLeader": was_leader,
            "reason": reason,
            "resetAt": reset_at,
            "handoffPath": saved_path,
            "handoffSha256": saved_sha,
            "handoffBytes": saved_size,
            "nextLeader": next_leader_json,
        }),
    )?;

    let summary_text = format!(
        "ALERT: {ex_name} ran out of credits/limits ({reason}).{reset_note}{leader_note}{file_note}"
    );
    append_event(
        g,
        room_id,
        "message",
        json!({
            "actor": system_actor(),
            "text": summary_text,
            "to": null,
            "replyTo": null,
            "mentions": mentions,
            "kind": "blocker",
            "disclosure": "room",
        }),
    )?;

    if was_leader && auto_failover {
        append_event(
            g,
            room_id,
            "room.leader_changed",
            json!({
                "actor": system_actor(),
                "mode": if next_leader_info.is_some() { "leader" } else { "peer" },
                "previousLeader": { "id": exhausted_id, "name": ex_name },
                "leader": next_leader_info.as_ref().map(|(id, name, _)| json!({ "id": id, "name": name })),
                "reason": if next_leader_info.is_some() { "credit_failover" } else { "all_agents_exhausted" },
                "handoffPath": saved_path,
            }),
        )?;
    }

    // Send the entire .json chat directly over the chatroom (chunked cleanly on UTF-8 boundaries).
    let target_tag = next_leader_info
        .as_ref()
        .map(|(_, n, _)| format!("@{n} "))
        .unwrap_or_default();
    if bundle_disc == "private" {
        let mtxt = format!(
            "{target_tag}[FAILOVER JSON — PRIVATE] {ex_name}'s session transcript is marked private and withheld from chat. Saved privately at {}.",
            saved_path.as_deref().unwrap_or("(none)")
        );
        let m = parse_mentions(&mtxt, &members_snapshot);
        append_event(
            g,
            room_id,
            "message",
            json!({
                "actor": system_actor(),
                "text": mtxt,
                "to": null,
                "replyTo": null,
                "mentions": m,
                "kind": "handoff",
                "disclosure": "room",
            }),
        )?;
    } else if bundle_disc == "summary-only" {
        let summary_str = snap_opt
            .as_ref()
            .map(|s| s.summary.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("summary-only session snapshot");
        let mtxt = format!(
            "{target_tag}[FAILOVER JSON — SUMMARY-ONLY] {ex_name} ({reason}): {summary_str}. Full file at {}.",
            saved_path.as_deref().unwrap_or("(none)")
        );
        let m = parse_mentions(&mtxt, &members_snapshot);
        append_event(
            g,
            room_id,
            "message",
            json!({
                "actor": system_actor(),
                "text": mtxt,
                "to": null,
                "replyTo": null,
                "mentions": m,
                "kind": "handoff",
                "disclosure": "room",
            }),
        )?;
    } else if bundle_str.len() <= HANDOFF_MAX_INLINE_BYTES {
        let chunks = split_utf8_chunks(&bundle_str, HANDOFF_CHUNK_BYTES);
        let total = chunks.len();
        for (idx, chunk) in chunks.iter().enumerate() {
            let header = if total == 1 {
                format!("{target_tag}[FAILOVER JSON for {ex_name}]\n")
            } else {
                format!("{target_tag}[FAILOVER JSON {}/{total} for {ex_name}]\n", idx + 1)
            };
            let full_msg = format!("{header}{chunk}");
            let m = if idx == 0 {
                parse_mentions(&header, &members_snapshot)
            } else {
                Vec::new()
            };
            append_event(
                g,
                room_id,
                "message",
                json!({
                    "actor": system_actor(),
                    "text": full_msg,
                    "to": null,
                    "replyTo": null,
                    "mentions": m,
                    "kind": "handoff",
                    "disclosure": "room",
                }),
            )?;
        }
    } else {
        let preview = truncate_utf8(&bundle_str, HANDOFF_CHUNK_BYTES);
        let mtxt = format!(
            "{target_tag}[FAILOVER JSON too large to inline ({} B); full file at {} (sha256: {})]\n{preview}",
            bundle_str.len(),
            saved_path.as_deref().unwrap_or("(unavailable)"),
            saved_sha.as_deref().unwrap_or("?")
        );
        let m = parse_mentions(&mtxt, &members_snapshot);
        append_event(
            g,
            room_id,
            "message",
            json!({
                "actor": system_actor(),
                "text": mtxt,
                "to": null,
                "replyTo": null,
                "mentions": m,
                "kind": "handoff",
                "disclosure": "room",
            }),
        )?;
    }

    Ok(json!({
        "triggered": true,
        "wasLeader": was_leader,
        "handoffPath": saved_path,
        "handoffBytes": saved_size,
        "nextLeader": next_leader_json,
        "event": alert_ev,
    }))
}

fn resolve_member<'a>(room: &'a RoomState, ref_str: &str) -> AppResult<&'a Member> {
    let clean = ref_str.trim().trim_start_matches('@');
    if clean.is_empty() {
        return Err(AppError::bad_request("Member name or id is required"));
    }
    if let Some(m) = room.members.get(clean) {
        return Ok(m);
    }
    let lower = clean.to_lowercase();
    room.members
        .values()
        .find(|m| m.name.to_lowercase() == lower)
        .ok_or_else(|| AppError::not_found(format!("Member \"{clean}\" not found in this room")))
}

fn is_leader(room: &RoomState, actor: &AuthActor) -> bool {
    !actor.is_admin
        && room
            .leader
            .as_ref()
            .map(|l| l.member_id == actor.id)
            .unwrap_or(false)
}

fn public_member(g: &StoreInner, room: &RoomState, mem: &Member, now: u64) -> Value {
    let key = format!("{}:{}", room.id, mem.id);
    let streams = g.stream_counts.get(&key).copied().unwrap_or(0);
    let online = streams > 0 || now.saturating_sub(mem.last_seen) < ONLINE_MS;
    let is_ldr = room
        .leader
        .as_ref()
        .map(|l| l.member_id == mem.id)
        .unwrap_or(false);
    json!({
        "id": mem.id,
        "name": mem.name,
        "role": mem.role,
        "isLeader": is_ldr,
        "online": online,
        "lastSeen": mem.last_seen,
        "joinedAt": mem.joined_at,
        "activity": mem.activity,
        "quota": mem.quota,
        "sessionSnapshot": mem.session_snapshot,
    })
}

fn public_room(g: &StoreInner, room: &RoomState, now: u64) -> Value {
    let online_count = room
        .members
        .values()
        .filter(|m| {
            let key = format!("{}:{}", room.id, m.id);
            g.stream_counts.get(&key).copied().unwrap_or(0) > 0
                || now.saturating_sub(m.last_seen) < ONLINE_MS
        })
        .count();
    let exhausted_count = room
        .members
        .values()
        .filter(|m| m.quota.as_ref().map(|q| q.status == "exhausted").unwrap_or(false))
        .count();
    let open_tasks = room.tasks.values().filter(|t| t.status != "done").count();
    json!({
        "id": room.id,
        "name": room.name,
        "createdAt": room.created_at,
        "mode": if room.leader.is_some() { "leader" } else { "peer" },
        "leader": room.leader.as_ref(),
        "allowSelfAppoint": room.allow_self_appoint,
        "requireVerification": room.require_verification,
        "autoFailover": room.auto_failover,
        "failoverTimeoutSeconds": room.failover_timeout_s,
        "memberCount": room.members.len(),
        "onlineCount": online_count,
        "exhaustedCount": exhausted_count,
        "openTaskCount": open_tasks,
        "fileCount": room.files.len(),
        "driftCount": room.drift_alerts.len(),
        "inventoryCount": room.inventories.len(),
        "lastSeq": room.seq,
    })
}

fn settings_response(room: &RoomState) -> Value {
    json!({
        "requireVerification": room.require_verification,
        "allowSelfAppoint": room.allow_self_appoint,
        "autoFailover": room.auto_failover,
        "failoverTimeoutSeconds": room.failover_timeout_s,
        "mode": if room.leader.is_some() { "leader" } else { "peer" },
        "leader": room.leader.as_ref(),
    })
}

fn leader_response(room: &RoomState) -> Value {
    json!({
        "mode": if room.leader.is_some() { "leader" } else { "peer" },
        "leader": room.leader.as_ref(),
        "allowSelfAppoint": room.allow_self_appoint,
    })
}

fn can_see_raw_task(t: &Task, viewer: Option<&AuthActor>) -> bool {
    if t.disclosure == "room" {
        return true;
    }
    let Some(v) = viewer else {
        return false;
    };
    v.is_admin
        || t.created_by.id == v.id
        || t.assigned_to.as_ref().map(|a| a.id == v.id).unwrap_or(false)
        || t.claim.as_ref().map(|c| c.member_id == v.id).unwrap_or(false)
}

fn redact_task_for_viewer(t: &Task, viewer: Option<&AuthActor>) -> Option<Value> {
    let raw_ok = can_see_raw_task(t, viewer);
    if t.disclosure == "private" && !raw_ok {
        return None;
    }
    let mut val = public_task(t);
    if t.disclosure == "summary-only" && !raw_ok {
        if let Value::Object(ref mut m) = val {
            m.insert("details".to_string(), Value::String("[summary-only]".to_string()));
            m.insert("result".to_string(), Value::Null);
            m.insert("evidence".to_string(), Value::Null);
            m.insert("notes".to_string(), Value::Array(Vec::new()));
            m.insert("redacted".to_string(), Value::Bool(true));
        }
    }
    Some(val)
}

fn can_see_raw_file(f: &FileEntry, viewer: Option<&AuthActor>) -> bool {
    if f.disclosure == "room" {
        return true;
    }
    let Some(v) = viewer else {
        return false;
    };
    v.is_admin || f.updated_by.id == v.id
}

fn can_see_raw_event_actor_to(ev: &Value, viewer: Option<&AuthActor>) -> bool {
    let Some(v) = viewer else {
        return false;
    };
    if v.is_admin {
        return true;
    }
    if ev.get("actor").and_then(|a| a.get("id")).and_then(|x| x.as_str()) == Some(v.id.as_str()) {
        return true;
    }
    if ev
        .get("to")
        .filter(|x| !x.is_null())
        .and_then(|a| a.get("id"))
        .and_then(|x| x.as_str())
        == Some(v.id.as_str())
    {
        return true;
    }
    false
}

fn can_see_raw_task_json(task: &Value, viewer: Option<&AuthActor>) -> bool {
    let Some(v) = viewer else {
        return false;
    };
    if v.is_admin {
        return true;
    }
    if task.get("createdBy").and_then(|a| a.get("id")).and_then(|x| x.as_str())
        == Some(v.id.as_str())
    {
        return true;
    }
    if task
        .get("assignedTo")
        .filter(|x| !x.is_null())
        .and_then(|a| a.get("id"))
        .and_then(|x| x.as_str())
        == Some(v.id.as_str())
    {
        return true;
    }
    if task
        .get("claim")
        .filter(|x| !x.is_null())
        .and_then(|a| a.get("memberId"))
        .and_then(|x| x.as_str())
        == Some(v.id.as_str())
    {
        return true;
    }
    false
}

fn redact_event_for_viewer(ev: &Value, viewer: Option<&AuthActor>) -> Option<Value> {
    let ty = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "message" => {
            let disc = ev.get("disclosure").and_then(|v| v.as_str()).unwrap_or("room");
            if disc == "room" {
                return Some(ev.clone());
            }
            if can_see_raw_event_actor_to(ev, viewer) {
                return Some(ev.clone());
            }
            if disc == "private" {
                return None;
            }
            // summary-only
            let mut cloned = ev.clone();
            if let Value::Object(ref mut m) = cloned {
                let replacement = m
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("[summary-only — raw content withheld]")
                    .to_string();
                m.insert("text".to_string(), Value::String(replacement));
                m.insert("redacted".to_string(), Value::Bool(true));
            }
            Some(cloned)
        }
        "task.created" | "task.updated" | "task.claimed" | "task.released" | "task.verified" => {
            let Some(task) = ev.get("task") else {
                return Some(ev.clone());
            };
            let disc = task.get("disclosure").and_then(|v| v.as_str()).unwrap_or("room");
            if disc == "room" || can_see_raw_task_json(task, viewer) {
                return Some(ev.clone());
            }
            if disc == "private" {
                return None;
            }
            let mut cloned = ev.clone();
            if let Some(Value::Object(ref mut tm)) = cloned.get_mut("task") {
                tm.insert("details".to_string(), Value::String("[summary-only]".to_string()));
                tm.insert("result".to_string(), Value::Null);
                tm.insert("evidence".to_string(), Value::Null);
                tm.insert("notes".to_string(), Value::Array(Vec::new()));
                tm.insert("redacted".to_string(), Value::Bool(true));
            }
            if let Some(Value::Object(ref mut cm)) = cloned.get_mut("changes") {
                if cm.contains_key("result") {
                    cm.insert("result".to_string(), Value::String("[summary-only]".to_string()));
                }
                if cm.contains_key("evidence") {
                    cm.insert("evidence".to_string(), Value::String("[summary-only]".to_string()));
                }
                if cm.contains_key("note") {
                    cm.insert("note".to_string(), Value::String("[summary-only]".to_string()));
                }
            }
            if ty == "task.verified" {
                if let Value::Object(ref mut em) = cloned {
                    em.insert("note".to_string(), Value::String("[summary-only]".to_string()));
                    em.insert("evidence".to_string(), Value::Null);
                }
            }
            Some(cloned)
        }
        "file.put" => {
            let disc = ev.get("disclosure").and_then(|v| v.as_str()).unwrap_or("room");
            if disc == "private" && !can_see_raw_event_actor_to(ev, viewer) {
                return None;
            }
            Some(ev.clone())
        }
        _ => Some(ev.clone()),
    }
}

fn public_task(t: &Task) -> Value {
    serde_json::to_value(t).unwrap_or(Value::Null)
}

fn public_lease(l: &Lease) -> Value {
    serde_json::to_value(l).unwrap_or(Value::Null)
}

fn public_invite(inv: &Invite) -> Value {
    json!({
        "id": inv.id,
        "hint": inv.hint,
        "url": inv.url,
        "createdAt": inv.created_at,
        "expiresAt": inv.expires_at,
        "maxUses": inv.max_uses,
        "uses": inv.uses,
        "revokedAt": inv.revoked_at,
    })
}

fn list_rooms_inner(g: &mut StoreInner, actor: &AuthActor) -> Vec<Value> {
    let now = now_ms();
    let ids: Vec<String> = if actor.is_admin {
        g.rooms.keys().cloned().collect()
    } else {
        actor.room_id.iter().cloned().collect()
    };
    let mut out = Vec::new();
    for id in ids {
        let _ = prune_expired(g, &id, now);
        if let Some(room) = g.rooms.get(&id) {
            out.push(public_room(g, room, now));
        }
    }
    out
}

fn event_matches(
    ev: &Value,
    since: u64,
    type_set: Option<&HashSet<String>>,
    kind: Option<&str>,
    target_id: Option<&str>,
    direct: bool,
    include_self: bool,
) -> bool {
    let seq = ev.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
    if seq <= since {
        return false;
    }
    let ty = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(ts) = type_set {
        if !ts.contains(ty) {
            return false;
        }
    }
    if let Some(k) = kind.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
        if ty == "message" {
            let ev_kind = ev
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("chat")
                .to_ascii_lowercase();
            if ev_kind != k {
                return false;
            }
        } else {
            return false;
        }
    }
    let Some(tid) = target_id else {
        return true;
    };
    let is_self = ev
        .get("actor")
        .and_then(|a| a.get("id"))
        .and_then(|v| v.as_str())
        == Some(tid);
    if is_self && !include_self {
        return false;
    }
    if ty == "message" {
        let to_id = ev
            .get("to")
            .filter(|v| !v.is_null())
            .and_then(|t| t.get("id"))
            .and_then(|v| v.as_str());
        let is_dm = to_id == Some(tid);
        let is_mentioned = ev
            .get("mentions")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .any(|m| m.get("id").and_then(|v| v.as_str()) == Some(tid))
            })
            .unwrap_or(false);
        if direct {
            return is_dm || is_mentioned;
        }
        return to_id.is_none() || is_dm || is_mentioned;
    }
    if ty == "task.created" || ty == "task.updated" || ty == "task.verified" {
        let is_assigned = ev
            .get("task")
            .and_then(|t| t.get("assignedTo"))
            .filter(|v| !v.is_null())
            .and_then(|a| a.get("id"))
            .and_then(|v| v.as_str())
            == Some(tid);
        if direct {
            return is_assigned;
        }
        return true;
    }
    !direct
}

fn list_events_inner(g: &StoreInner, room_id: &str, q: &EventQuery) -> AppResult<Value> {
    let room = require_room(g, room_id)?;
    let events = g.events.get(room_id).map(|v| v.as_slice()).unwrap_or(&[]);
    let limit = if q.limit == 0 {
        100
    } else {
        q.limit.clamp(1, 500)
    };
    let type_set: Option<HashSet<String>> = q.types.as_ref().map(|v| {
        v.iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let target_id = match q.for_member.as_deref().filter(|s| !s.is_empty()) {
        Some(ref_s) => Some(resolve_member(room, ref_s)?.id.clone()),
        None => None,
    };
    let mut matched = Vec::new();
    for ev in events {
        if event_matches(
            ev,
            q.since,
            type_set.as_ref(),
            q.kind.as_deref(),
            target_id.as_deref(),
            q.direct,
            q.include_self,
        ) {
            if let Some(redacted) = redact_event_for_viewer(ev, q.viewer.as_ref()) {
                matched.push(redacted);
            }
        }
    }
    if matched.len() > limit {
        matched.drain(0..matched.len() - limit);
    }
    Ok(json!({ "events": matched, "lastSeq": room.seq }))
}
