use crate::util::{
    ct_eq_hex, decode_invite, encode_invite, format_iso_utc, is_binary_buffer, normalize_rel_path,
    now_ms, random_code, random_id, random_token, set_mode_600, sha256_hex, validate_name,
    validate_room_name, write_bytes_atomic, write_json_atomic, create_dir_private, AppError,
    AppResult, ONLINE_MS, VERSION,
};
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

fn is_valid_room_id(id: &str) -> bool {
    id.len() == 15
        && id.starts_with("rm_")
        && id[3..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_valid_status(s: &str) -> bool {
    matches!(s, "open" | "in_progress" | "blocked" | "done")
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
struct Member {
    id: String,
    name: String,
    role: String,
    token_hash: String,
    joined_at: u64,
    last_seen: u64,
    #[serde(default)]
    activity: String,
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
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    pub since: u64,
    pub limit: usize,
    pub types: Option<Vec<String>>,
    pub for_member: Option<String>,
    pub direct: bool,
    pub include_self: bool,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub details: Option<String>,
    pub tags: Option<Vec<String>>,
    pub status: Option<String>,
    pub result: Option<Option<String>>,
    pub note: Option<String>,
    pub assigned_to: Option<Option<String>>,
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
        };

        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            created_admin_token,
        })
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
            "features": ["chat", "dm", "mentions", "tasks", "workspace", "leases", "leader-mode", "sse", "long-poll"]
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
            let _ = save_room(&g, &room_id);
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
            members: BTreeMap::new(),
            invites: BTreeMap::new(),
            tasks: BTreeMap::new(),
            files: BTreeMap::new(),
            history: BTreeMap::new(),
            leases: BTreeMap::new(),
        };
        create_dir_private(&g.rooms_dir.join(&id).join("blobs"))?;
        let pub_room = public_room(&g, &room, now_ms());
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        g.rooms.insert(id.clone(), room);
        g.events.insert(id.clone(), Vec::new());
        g.channels.insert(id.clone(), tx);
        save_room(&g, &id)?;
        if !g.hub.room_ids.contains(&id) {
            g.hub.room_ids.push(id);
            write_json_atomic(&g.hub_file, &g.hub)?;
        }
        Ok(pub_room)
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
        save_room(&g, room_id)?;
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
        save_room(&g, room_id)?;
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
                save_room(&g, room_id)?;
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
            save_room(&g, room_id)?;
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

    pub fn post_message(
        &self,
        room_id: &str,
        actor: &AuthActor,
        text: &str,
        to: Option<&str>,
        reply_to: Option<u64>,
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
        let ev = append_event(
            &mut g,
            room_id,
            "message",
            json!({
                "actor": actor.actor_ref(),
                "text": trimmed,
                "to": target,
                "replyTo": reply_to,
                "mentions": mentions,
            }),
        )?;
        Ok(json!({ "message": ev, "event": ev }))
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
        let (immediate, mut rx, target_id, type_set) = {
            let g = self.inner.lock().unwrap();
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
            (imm, rx, target_id, type_set)
        };
        let _ = immediate;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            match tokio::time::timeout(deadline - now, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if event_matches(
                        &ev,
                        q.since,
                        type_set.as_ref(),
                        target_id.as_deref(),
                        q.direct,
                        q.include_self,
                    ) {
                        break;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => break,
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Err(_) => break,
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
        target_id: Option<&str>,
        direct: bool,
        include_self: bool,
    ) -> bool {
        event_matches(ev, since, types, target_id, direct, include_self)
    }

    // ---- Tasks ----
    pub fn list_tasks(
        &self,
        room_id: &str,
        status: Option<&str>,
        tag: Option<&str>,
        assignee: Option<&str>,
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
        Ok(tasks.into_iter().map(public_task).collect())
    }

    pub fn create_task(
        &self,
        room_id: &str,
        actor: &AuthActor,
        title: &str,
        details: Option<&str>,
        tags: Option<Vec<String>>,
        assigned_to: Option<&str>,
    ) -> AppResult<Value> {
        let clean_title: String = title.trim().chars().take(200).collect();
        if clean_title.is_empty() {
            return Err(AppError::bad_request("Task title is required"));
        }
        let clean_details: String = details.unwrap_or("").chars().take(16_000).collect();
        let mut g = self.inner.lock().unwrap();
        let assignee = {
            let room = require_room(&g, room_id)?;
            match assigned_to.map(str::trim).filter(|s| !s.is_empty()) {
                Some(a) => {
                    let mem = resolve_member(room, a)?;
                    Some(ActorRef {
                        id: mem.id.clone(),
                        name: mem.name.clone(),
                    })
                }
                None => None,
            }
        };
        let now = now_ms();
        let task = Task {
            id: random_id("tk_", 4),
            title: clean_title,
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
        };
        let pub_task = public_task(&task);
        let task_id = task.id.clone();
        require_room_mut(&mut g, room_id)?.tasks.insert(task_id.clone(), task);
        append_event(
            &mut g,
            room_id,
            "task.created",
            json!({ "actor": actor.actor_ref(), "taskId": task_id, "task": pub_task }),
        )?;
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

        let (privileged, mode_is_leader, leader_name, resolved_assignee) = {
            let room = require_room(&g, room_id)?;
            let priv_ok = actor.is_admin || is_leader(room, actor);
            let mode_leader = room.mode == "leader";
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
            (priv_ok, mode_leader, lname, resolved)
        };

        let mut changes = Map::new();
        let pub_task = {
            let room = require_room_mut(&mut g, room_id)?;
            let task = room
                .tasks
                .get_mut(task_id)
                .ok_or_else(|| AppError::not_found(format!("Task \"{task_id}\" not found")))?;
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
            if other_claimed && !privileged && (patch.status.is_some() || patch.result.is_some()) {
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
                        "Invalid status \"{status}\". Use: open, in_progress, blocked, done"
                    )));
                }
                if s == "done" || s == "open" {
                    task.claim = None;
                }
                task.status = s.clone();
                changes.insert("status".to_string(), Value::String(s));
            }
            if let Some(result) = patch.result {
                let r = result.map(|s| s.chars().take(16_000).collect::<String>());
                changes.insert("result".to_string(), serde_json::to_value(&r)?);
                task.result = r;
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
    pub fn tree(&self, room_id: &str, prefix: Option<&str>) -> AppResult<Value> {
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
            let lease = room
                .leases
                .values()
                .find(|l| lease_covers_path(l, p))
                .map(public_lease);
            files.push(json!({
                "path": p,
                "rev": meta.rev,
                "size": meta.size,
                "sha256": meta.sha256,
                "updatedAt": meta.updated_at,
                "updatedBy": meta.updated_by,
                "note": meta.note,
                "lease": lease,
            }));
        }
        Ok(json!({ "files": files, "leases": active_leases }))
    }

    pub fn get_file(&self, room_id: &str, file_path: &str, rev: Option<u64>) -> AppResult<FileBlob> {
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
    ) -> AppResult<Value> {
        let norm = normalize_rel_path(file_path, false)?;
        let mut g = self.inner.lock().unwrap();
        if data.len() > g.max_file_bytes {
            return Err(AppError::payload_too_large(format!(
                "File exceeds max size of {} bytes",
                g.max_file_bytes
            )));
        }
        prune_expired(&mut g, room_id, now_ms())?;

        // Lease & OCC & STORM stale-dependency checks
        {
            let room = require_room(&g, room_id)?;
            if !force {
                if let Some(blocking) = room
                    .leases
                    .values()
                    .find(|l| l.member_id != actor.id && lease_covers_path(l, &norm))
                {
                    let mut extra = Map::new();
                    extra.insert("lease".to_string(), public_lease(blocking));
                    return Err(AppError::conflict(format!(
                        "Path \"{norm}\" is leased by {} until {}",
                        blocking.member_name,
                        format_iso_utc(blocking.expires_at)
                    ))
                    .with_extra(extra));
                }
            }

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
                        if cur.size <= 64 * 1024 {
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
                    return Err(AppError::conflict(format!(
                        "Conflict on \"{norm}\": expected rev {expected}, current rev is {current_rev}{detail}"
                    ))
                    .with_extra(extra));
                }
            }

            if !force {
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
                        return Err(AppError::conflict(format!(
                            "Stale dependencies while writing \"{norm}\": {}",
                            summary.join(", ")
                        ))
                        .with_extra(extra));
                    }
                }
            }
        }

        let sha = sha256_hex(data);
        let bp = blob_path(&g, room_id, &sha)?;
        if !bp.exists() {
            write_bytes_atomic(&bp, data)?;
        }

        let clean_note: String = note.trim().chars().take(300).collect();
        let now = now_ms();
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

    pub fn history(&self, room_id: &str, file_path: &str) -> AppResult<Value> {
        let norm = normalize_rel_path(file_path, false)?;
        let g = self.inner.lock().unwrap();
        let room = require_room(&g, room_id)?;
        let hist = room
            .history
            .get(&norm)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| AppError::not_found(format!("No history found for \"{norm}\"")))?;
        Ok(json!({ "path": norm, "revisions": hist }))
    }

    pub fn search(&self, room_id: &str, query: &str, prefix: Option<&str>) -> AppResult<Value> {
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

fn save_room(g: &StoreInner, room_id: &str) -> AppResult<()> {
    let room = require_room(g, room_id)?;
    let path = g.rooms_dir.join(room_id).join("room.json");
    write_json_atomic(&path, room)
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
    let ev_path = g.rooms_dir.join(room_id).join("events.ndjson");
    if let Some(parent) = ev_path.parent() {
        create_dir_private(parent)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(&ev_path)?;
    writeln!(f, "{}", serde_json::to_string(&ev)?)?;
    drop(f);
    set_mode_600(&ev_path);
    save_room(g, room_id)?;
    g.events.entry(room_id.to_string()).or_default().push(ev.clone());
    if let Some(tx) = g.channels.get(room_id) {
        let _ = tx.send(ev.clone());
    }
    Ok(ev)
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
    Ok(())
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
    let open_tasks = room.tasks.values().filter(|t| t.status != "done").count();
    json!({
        "id": room.id,
        "name": room.name,
        "createdAt": room.created_at,
        "mode": if room.leader.is_some() { "leader" } else { "peer" },
        "leader": room.leader.as_ref(),
        "allowSelfAppoint": room.allow_self_appoint,
        "memberCount": room.members.len(),
        "onlineCount": online_count,
        "openTaskCount": open_tasks,
        "fileCount": room.files.len(),
        "lastSeq": room.seq,
    })
}

fn leader_response(room: &RoomState) -> Value {
    json!({
        "mode": if room.leader.is_some() { "leader" } else { "peer" },
        "leader": room.leader.as_ref(),
        "allowSelfAppoint": room.allow_self_appoint,
    })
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
    if ty == "task.created" || ty == "task.updated" {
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
            target_id.as_deref(),
            q.direct,
            q.include_self,
        ) {
            matched.push(ev.clone());
        }
    }
    if matched.len() > limit {
        matched.drain(0..matched.len() - limit);
    }
    Ok(json!({ "events": matched, "lastSeq": room.seq }))
}
