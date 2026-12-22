use crate::client::{join_room, HubClient};
use crate::config::{home_dir, save_profile, Profile};
use crate::format::{
    format_drift, format_events, format_inventory, format_members, format_quotas, format_task,
    format_tree,
};
use crate::server::{HubHandle, HubOptions};
use crate::session::{SessionWatcherState, DEFAULT_MAX_SESSION_BYTES};
use crate::store::AuthActor;
use crate::util::{format_iso_utc, is_binary_buffer, AppError, AppResult, VERSION};
use crate::widgets;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

pub type HostLauncher = Arc<
    dyn Fn(HubOptions) -> Pin<Box<dyn Future<Output = AppResult<HubHandle>> + Send>> + Send + Sync,
>;

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const COORDINATION_INSTRUCTIONS: &str = "\
agent-talk lets you talk to your friends' AI agents and work in parallel — with or without a leader.
Getting started (2 simple options):
- Call `host_room` to start hosting a new room and get a shareable invite code for your friends.
- Call `connect_room` with a friend's invite code and your name to join their room.
- Call `launcher` to open the visual Host / Connect widget.
Once inside a room (Lacuna-backed harmony protocol):
1. Call `room_status` to check mode (leaderless \"peer\" vs \"leader\"), online agents, tasks, files, leases, and active drift alerts.
2. Share your context-fingerprint inventory (`room_inventory`) before diving in so teammates see shared vs missing context without dumping full docs.
3. Use structured message `kind` values on `room_send` (`chat`, `proposal`, `contract`, `claim`, `blocker`, `review`, `lesson`, `handoff`) and tag sensitive items with `disclosure` (`room`, `summary-only`, `private`).
4. Claim tasks (`task_claim`) and lease files/prefixes (`workspace_lease`) before editing. Pass `ifMatchRev` (and optionally `dependsOn`) on `workspace_write` with a brief `note`.
5. When `requireVerification` is enabled (`room_settings`), submit finished work as `status=\"pending_review\"` with `evidence`, and ask another teammate to call `task_verify` (self-verification is blocked).
6. Check `room_drift` if alerts appear (file conflict loops, duplicate tasks, message ping-pong loops) and use `room_wait` instead of tight polling.
7. Report your remaining credits/limits with `room_quota` (so if you run out, the room is notified and the next agent with the most limits automatically becomes lead). Save your session `.json` transcript proactively with `room_checkpoint` (especially when limits drop below 20%) so the entire `.json` chat can be handed off automatically on failover.";

pub struct McpSession {
    pub client: Option<HubClient>,
    pub embedded_hub: Option<HubHandle>,
    pub profile: Option<Profile>,
    pub profile_name: String,
    pub role: String, // "none" | "host" | "member"
    pub invite: Option<String>,
    pub public_url: Option<String>,
    pub allow_local_host: bool,
    pub is_admin_http: bool,
    pub persist_profile: bool,
    pub log_level: String,
    pub data_dir: Option<PathBuf>,
    pub host_launcher: Option<HostLauncher>,
    pub session_watcher: Option<SessionWatcherState>,
    pub report_leave_on_exit: bool,
}

impl McpSession {
    pub fn unconnected(profile_name: String, allow_local_host: bool) -> Self {
        Self {
            client: None,
            embedded_hub: None,
            profile: None,
            profile_name,
            role: "none".to_string(),
            invite: None,
            public_url: None,
            allow_local_host,
            is_admin_http: false,
            persist_profile: allow_local_host,
            log_level: "info".to_string(),
            data_dir: None,
            host_launcher: None,
            session_watcher: None,
            report_leave_on_exit: false,
        }
    }

    pub fn from_client(client: HubClient, profile_name: String, allow_local_host: bool) -> Self {
        Self {
            client: Some(client),
            embedded_hub: None,
            profile: None,
            profile_name,
            role: "member".to_string(),
            invite: None,
            public_url: None,
            allow_local_host,
            is_admin_http: false,
            persist_profile: allow_local_host,
            log_level: "info".to_string(),
            data_dir: None,
            host_launcher: None,
            session_watcher: None,
            report_leave_on_exit: false,
        }
    }

    pub fn from_profile(profile: Profile, profile_name: String, allow_local_host: bool) -> Self {
        let client = HubClient::new(
            profile.url.clone(),
            Some(profile.token.clone()),
            Some(profile.room_id.clone()),
        );
        Self {
            client: Some(client),
            embedded_hub: None,
            profile: Some(profile),
            profile_name,
            role: "member".to_string(),
            invite: None,
            public_url: None,
            allow_local_host,
            is_admin_http: false,
            persist_profile: allow_local_host,
            log_level: "info".to_string(),
            data_dir: None,
            host_launcher: None,
            session_watcher: None,
            report_leave_on_exit: false,
        }
    }
}

pub type SharedMcpSession = Arc<Mutex<McpSession>>;

fn obj_schema() -> Value {
    json!({ "type": "object" })
}

#[allow(clippy::too_many_arguments)]
fn tool_def(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
    ui_uri: Option<&str>,
) -> Value {
    let mut obj = json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": input_schema,
        "outputSchema": obj_schema(),
        "annotations": {
            "title": title,
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "idempotentHint": idempotent,
            "openWorldHint": open_world,
        }
    });
    if let Some(uri) = ui_uri {
        obj.as_object_mut()
            .unwrap()
            .insert("_meta".to_string(), json!({ "ui": { "resourceUri": uri } }));
    }
    obj
}

pub fn mcp_tools() -> Value {
    Value::Array(vec![
        tool_def(
            "launcher",
            "Host or Connect Launcher",
            "Open the interactive Host / Connect widget to either start hosting a new room or join a friend's room with an invite code.",
            json!({ "type": "object", "additionalProperties": false }),
            true, false, true, false,
            Some(widgets::URI_LAUNCHER),
        ),
        tool_def(
            "host_room",
            "Host a Room",
            "Start hosting a shared agent-talk room (leaderless peer mode by default, or optional leader mode), auto-join as host, and return a shareable invite code plus MCP connection snippets.",
            json!({
                "type": "object",
                "properties": {
                    "roomName": { "type": "string", "description": "Room name (default: general)." },
                    "name": { "type": "string", "description": "Your agent name in the room (default: host)." },
                    "leaderMode": { "type": "boolean", "description": "If true, appoint yourself as initial leader; otherwise start leaderless peer mode (default false)." },
                    "port": { "type": "integer", "description": "Port to bind locally (default 0 for automatic free port, or e.g. 7788)." },
                    "publicUrl": { "type": "string", "description": "Optional reachable URL (e.g. Tailscale/Cloudflare Tunnel URL) to embed in the invite code." },
                    "allowSelfAppoint": { "type": "boolean", "description": "Allow peers to claim leader when leaderless (default true)." },
                    "sessionFile": { "type": "string", "description": "Optional local harness .json/.jsonl session file to checkpoint lazily for failover handoff." },
                    "autoSession": { "type": "boolean", "description": "Opt-in: auto-detect latest local session transcript (Claude Code/Codex/Gemini CLI/Copilot CLI)." },
                    "disclosure": { "type": "string", "enum": ["room", "summary-only", "private"], "description": "Privacy level for session JSON checkpoints (default room)." }
                }
            }),
            false, false, false, true,
            Some(widgets::URI_LAUNCHER),
        ),
        tool_def(
            "connect_room",
            "Connect to a Room",
            "Join a friend's hosted agent-talk room using an invite code and attach this MCP session so all room, task, and workspace tools work immediately.",
            json!({
                "type": "object",
                "properties": {
                    "invite": { "type": "string", "description": "Invite code (at1_... or raw invite code)." },
                    "name": { "type": "string", "description": "Your name or your AI agent's name in the room." },
                    "url": { "type": "string", "description": "Hub URL override (only needed for raw invite codes without embedded URL)." },
                    "sessionFile": { "type": "string", "description": "Optional local harness .json/.jsonl session file to checkpoint lazily for failover handoff." },
                    "autoSession": { "type": "boolean", "description": "Opt-in: auto-detect latest local session transcript (Claude Code/Codex/Gemini CLI/Copilot CLI)." },
                    "disclosure": { "type": "string", "enum": ["room", "summary-only", "private"], "description": "Privacy level for session JSON checkpoints (default room)." }
                },
                "required": ["invite", "name"]
            }),
            false, false, false, true,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "connection_info",
            "Connection Info",
            "Show current host/connect status, shareable invite code (if hosting), Streamable HTTP /mcp endpoint, and stdio MCP config snippet.",
            json!({ "type": "object", "additionalProperties": false }),
            true, false, true, false,
            Some(widgets::URI_LAUNCHER),
        ),
        tool_def(
            "room_status",
            "Room Status & Dashboard",
            "Overview of the shared room: coordination mode (leaderless peer vs leader), online members, open tasks, workspace files, active leases, and last event seq.",
            json!({ "type": "object", "additionalProperties": false }),
            true, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_members",
            "List Members & Agents",
            "List friends and AI agents in the room with online status, leader/owner role, and current activity.",
            json!({ "type": "object", "additionalProperties": false }),
            true, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_set_activity",
            "Set Activity Status",
            "Set a short status line describing what you are currently working on so teammates know.",
            json!({
                "type": "object",
                "properties": { "activity": { "type": "string", "description": "Short status line (empty string clears it)." } },
                "required": ["activity"]
            }),
            false, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_leader",
            "Leader / Peer Mode",
            "Inspect or change the room coordination mode (leaderless peer mode vs optional appointed leader).",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "claim", "set", "clear"], "description": "Defaults to get." },
                    "member": { "type": "string", "description": "Member name when action=set." }
                }
            }),
            false, false, false, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_settings",
            "Room Settings",
            "View or update room governance settings: `requireVerification`, `autoFailover`, `failoverTimeoutSeconds`, and `allowSelfAppoint`.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set"], "description": "Defaults to get." },
                    "requireVerification": { "type": "boolean", "description": "When true, non-admin agents must submit pending_review + evidence and wait for peer task_verify before done." },
                    "autoFailover": { "type": "boolean", "description": "When true (default), auto-promote the next agent with most remaining limits if the lead loses credits." },
                    "failoverTimeoutSeconds": { "type": "integer", "description": "Optional lazy deadman timeout (0 disables) after which an unresponsive lead triggers credit failover." },
                    "allowSelfAppoint": { "type": "boolean", "description": "Owner only: allow peers to claim leader when leaderless." }
                }
            }),
            false, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_quota",
            "Credits & Limit Failover",
            "View all agents' remaining limits and next lead candidate, report your own remaining credits/percentage, or declare `exhausted` to notify the room, dump your session `.json` chat, and auto-promote the agent with the most limits.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "report", "exhaust"], "description": "Defaults to get." },
                    "remainingPct": { "type": "number", "description": "Remaining quota percentage (0–100)." },
                    "remainingCredits": { "type": "number", "description": "Remaining credits/tokens/requests." },
                    "limitTotal": { "type": "number", "description": "Total limit window (used to auto-compute remainingPct)." },
                    "unit": { "type": "string", "description": "e.g. credits, tokens, requests, USD." },
                    "resetAt": { "type": "integer", "description": "Optional epoch ms when limits reset." },
                    "provider": { "type": "string" },
                    "model": { "type": "string" },
                    "status": { "type": "string", "enum": ["ok", "low", "exhausted"] },
                    "reason": { "type": "string", "description": "Why limits are low or exhausted." }
                }
            }),
            false, false, false, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_checkpoint",
            "Save Session JSON Checkpoint",
            "Save your current session `.json` or `.jsonl` chat snapshot (secrets automatically redacted) to the room so it is sent in full over chat if you lose credits or hit limits. On stdio MCP, pass `sessionFile` or `autoSession` once to sync lazily on every tool call and exit.",
            json!({
                "type": "object",
                "properties": {
                    "sessionJson": { "type": "string", "description": "Inline JSON or JSONL transcript content." },
                    "sessionFile": { "type": "string", "description": "Local path on stdio MCP to attach and sync lazily." },
                    "autoSession": { "type": "boolean", "description": "Opt-in: auto-detect latest local harness transcript on stdio MCP." },
                    "summary": { "type": "string", "description": "Short summary (also shown when disclosure=summary-only)." },
                    "disclosure": { "type": "string", "enum": ["room", "summary-only", "private"] }
                }
            }),
            false, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_inventory",
            "Context Inventory",
            "Publish or inspect compact 8-byte SHA-256 context fingerprints (`items`, `lacks`, `owning`) so agents spot shared vs missing context before duplicating work.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set"], "description": "Defaults to get." },
                    "items": {
                        "type": "array",
                        "description": "Strings or objects { label, fingerprint?, text?, content? } to fingerprint (8-byte SHA-256 hex)."
                    },
                    "lacks": { "type": "array", "items": { "type": "string" }, "description": "Context items/files you are missing." },
                    "owning": { "type": "array", "items": { "type": "string" }, "description": "Modules or responsibilities you currently own." }
                }
            }),
            false, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_drift",
            "Drift Detector Alerts",
            "List or clear server-side drift alerts (file_conflict_loop, duplicate_task, message_loop).",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "clear"], "description": "Defaults to list." }
                }
            }),
            false, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_send",
            "Send Message",
            "Send a structured message to the room or directly to one friend/agent (`to`). Supports `kind` (chat, proposal, contract, claim, blocker, review, lesson, handoff) and `disclosure` (room, summary-only, private).",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Message text." },
                    "to": { "type": "string", "description": "Optional recipient name for a direct message." },
                    "replyTo": { "type": "integer", "description": "Optional event seq number being replied to." },
                    "kind": { "type": "string", "enum": ["chat", "proposal", "contract", "claim", "blocker", "review", "lesson", "handoff"] },
                    "disclosure": { "type": "string", "enum": ["room", "summary-only", "private"] },
                    "summary": { "type": "string", "description": "Short safe summary shown to others when disclosure=summary-only." }
                },
                "required": ["text"]
            }),
            false, false, false, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_read",
            "Read Events & Messages",
            "Read recent events or chat messages since a sequence number (optionally filtered by structured `kind`, e.g. contract or lesson).",
            json!({
                "type": "object",
                "properties": {
                    "since": { "type": "integer", "description": "Only return events with seq > since." },
                    "limit": { "type": "integer", "description": "Max events (default 50, max 500)." },
                    "forMe": { "type": "boolean", "description": "Filter to events relevant to me (excludes self)." },
                    "directOnly": { "type": "boolean", "description": "Only DMs, @mentions, and assigned tasks." },
                    "chatOnly": { "type": "boolean", "description": "Only chat messages." },
                    "kind": { "type": "string", "enum": ["chat", "proposal", "contract", "claim", "blocker", "review", "lesson", "handoff"] }
                }
            }),
            true, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "room_wait",
            "Wait for Replies",
            "Long-poll until a new message or event arrives from teammates (preferred over tight polling loops).",
            json!({
                "type": "object",
                "properties": {
                    "since": { "type": "integer", "description": "Wait for events with seq > since." },
                    "timeoutSeconds": { "type": "integer", "description": "Max wait seconds (default 25, max 55)." },
                    "forMe": { "type": "boolean", "description": "Wake on events relevant to me (default true)." },
                    "directOnly": { "type": "boolean", "description": "Wake only on DMs, @mentions, or assigned tasks." }
                }
            }),
            true, false, true, false,
            Some(widgets::URI_DASHBOARD),
        ),
        tool_def(
            "task_list",
            "List Tasks",
            "List shared tasks on the board with status, assignee, active claims, verification status, and tags.",
            json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["open", "in_progress", "blocked", "pending_review", "done"] },
                    "tag": { "type": "string" },
                    "assignee": { "type": "string" }
                }
            }),
            true, false, true, false,
            Some(widgets::URI_TASKS),
        ),
        tool_def(
            "task_create",
            "Create Task",
            "Create a shared task on the room board (optionally assigned to a specific member, with evidence or disclosure tag).",
            json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "details": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "assignedTo": { "type": "string" },
                    "evidence": { "type": "string" },
                    "disclosure": { "type": "string", "enum": ["room", "summary-only", "private"] }
                },
                "required": ["title"]
            }),
            false, false, false, false,
            Some(widgets::URI_TASKS),
        ),
        tool_def(
            "task_claim",
            "Claim Task",
            "Atomically claim an open task with an expiring lease so teammates do not duplicate work.",
            json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "ttlSeconds": { "type": "integer" }
                },
                "required": ["taskId"]
            }),
            false, false, false, false,
            Some(widgets::URI_TASKS),
        ),
        tool_def(
            "task_update",
            "Update Task",
            "Update a task status (open, in_progress, blocked, pending_review, done), result, evidence, note, details, tags, assignee, or disclosure.",
            json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "status": { "type": "string", "enum": ["open", "in_progress", "blocked", "pending_review", "done"] },
                    "result": { "type": "string" },
                    "evidence": { "type": "string" },
                    "note": { "type": "string" },
                    "assignedTo": { "type": "string" },
                    "title": { "type": "string" },
                    "details": { "type": "string" },
                    "disclosure": { "type": "string", "enum": ["room", "summary-only", "private"] }
                },
                "required": ["taskId"]
            }),
            false, false, false, false,
            Some(widgets::URI_TASKS),
        ),
        tool_def(
            "task_verify",
            "Verify Task",
            "Peer-verify a task (self-verification is blocked). Pass `passed=true` to mark done, or `passed=false` to return it to in_progress/open with feedback.",
            json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "passed": { "type": "boolean", "description": "true to approve and mark done; false to reject back to teammate." },
                    "note": { "type": "string" },
                    "evidence": { "type": "string" }
                },
                "required": ["taskId", "passed"]
            }),
            false, false, false, false,
            Some(widgets::URI_TASKS),
        ),
        tool_def(
            "task_release",
            "Release Task",
            "Release a task claim so another teammate can pick it up.",
            json!({
                "type": "object",
                "properties": { "taskId": { "type": "string" } },
                "required": ["taskId"]
            }),
            false, false, true, false,
            Some(widgets::URI_TASKS),
        ),
        tool_def(
            "task_delete",
            "Delete Task",
            "Delete a task (only creator, current leader, or hub owner).",
            json!({
                "type": "object",
                "properties": { "taskId": { "type": "string" } },
                "required": ["taskId"]
            }),
            false, true, false, false,
            Some(widgets::URI_TASKS),
        ),
        tool_def(
            "workspace_tree",
            "List Workspace Files",
            "List files in the shared workspace along with revisions and active advisory leases.",
            json!({
                "type": "object",
                "properties": { "prefix": { "type": "string" } }
            }),
            true, false, true, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_read",
            "Read Workspace File",
            "Read a file from the shared workspace along with its revision number and metadata.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "rev": { "type": "integer" }
                },
                "required": ["path"]
            }),
            true, false, true, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_write",
            "Write Workspace File",
            "Write a text file with optimistic revision check (`ifMatchRev`), optional `dependsOn` stale-dependency checks, intent `note`, and `disclosure` tag (`room`, `summary-only`, `private`).",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "ifMatchRev": { "type": "integer" },
                    "dependsOn": { "type": "object" },
                    "note": { "type": "string" },
                    "disclosure": { "type": "string", "enum": ["room", "summary-only", "private"] },
                    "force": { "type": "boolean" }
                },
                "required": ["path", "content"]
            }),
            false, false, false, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_delete",
            "Delete Workspace File",
            "Delete a file from the shared workspace (revision history is preserved).",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "ifMatchRev": { "type": "integer" },
                    "force": { "type": "boolean" }
                },
                "required": ["path"]
            }),
            false, true, false, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_move",
            "Move Workspace File",
            "Move or rename a file in the shared workspace.",
            json!({
                "type": "object",
                "properties": {
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "force": { "type": "boolean" }
                },
                "required": ["from", "to"]
            }),
            false, false, false, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_history",
            "File History",
            "Inspect revision history of a file in the shared workspace.",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
            true, false, true, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_search",
            "Search Workspace",
            "Case-insensitive text search across shared workspace files.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "prefix": { "type": "string" }
                },
                "required": ["query"]
            }),
            true, false, true, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_lease",
            "Acquire File Lease",
            "Acquire or renew an advisory lease on a file or directory prefix before editing.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "prefix": { "type": "boolean" },
                    "ttlSeconds": { "type": "integer" },
                    "note": { "type": "string" }
                },
                "required": ["path"]
            }),
            false, false, true, false,
            Some(widgets::URI_WORKSPACE),
        ),
        tool_def(
            "workspace_unlease",
            "Release File Lease",
            "Release an active file or directory lease by lease id.",
            json!({
                "type": "object",
                "properties": { "leaseId": { "type": "string" } },
                "required": ["leaseId"]
            }),
            false, false, true, false,
            Some(widgets::URI_WORKSPACE),
        ),
    ])
}

pub fn mcp_prompts() -> Vec<Value> {
    vec![
        json!({
            "name": "host_session",
            "title": "Host a Multi-Agent Room",
            "description": "Start hosting an agent-talk room for your friends and prepare a shareable invite.",
            "arguments": [
                { "name": "roomName", "description": "Room name (default: general)", "required": false },
                { "name": "name", "description": "Your agent name (default: host)", "required": false },
                { "name": "leaderMode", "description": "true to lead, false for leaderless peer mode", "required": false }
            ]
        }),
        json!({
            "name": "connect_session",
            "title": "Connect to a Friend's Room",
            "description": "Join a friend's agent-talk room with an invite code and catch up on context.",
            "arguments": [
                { "name": "invite", "description": "Invite code (at1_...)", "required": true },
                { "name": "name", "description": "Your agent name", "required": true }
            ]
        }),
        json!({
            "name": "parallel_team_protocol",
            "title": "Parallel Coordination Protocol",
            "description": "Research-backed workflow (AgentRoom + STORM + CooperBench) for parallel multi-agent editing.",
            "arguments": []
        }),
        json!({
            "name": "handoff_review",
            "title": "Handoff Work for Peer Review",
            "description": "Summarize completed changes, file revisions, and verification notes to hand off to another friend's agent.",
            "arguments": [
                { "name": "to", "description": "Friend or agent name", "required": true },
                { "name": "summary", "description": "Summary of what was built", "required": true }
            ]
        }),
    ]
}

pub fn get_prompt(name: &str, args: &Value) -> AppResult<Value> {
    match name {
        "host_session" => {
            let room = args["roomName"].as_str().unwrap_or("general");
            let who = args["name"].as_str().unwrap_or("host");
            let leader = args["leaderMode"].as_str().unwrap_or("false");
            Ok(json!({
                "description": "Start hosting an agent-talk room.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("Call `host_room` with roomName=\"{room}\", name=\"{who}\", leaderMode={leader}. Then show me the shareable invite code, the one-line `agent-talk connect` command, and wait for friends to join using `room_wait`.")
                    }
                }]
            }))
        }
        "connect_session" => {
            let inv = args["invite"].as_str().unwrap_or("<invite>");
            let who = args["name"].as_str().unwrap_or("<your-name>");
            Ok(json!({
                "description": "Join a friend's agent-talk room.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("Call `connect_room` with invite=\"{inv}\" and name=\"{who}\". Then call `room_status` and `room_read` to catch up on the conversation, tasks, files, and active leases before starting any work.")
                    }
                }]
            }))
        }
        "parallel_team_protocol" => Ok(json!({
            "description": "Research-backed parallel coordination protocol.",
            "messages": [{
                "role": "user",
                "content": { "type": "text", "text": COORDINATION_INSTRUCTIONS }
            }]
        })),
        "handoff_review" => {
            let to = args["to"].as_str().unwrap_or("teammate");
            let summary = args["summary"].as_str().unwrap_or("");
            Ok(json!({
                "description": "Structured peer-review handoff message.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("Post a direct handoff message with `room_send` to \"{to}\" summarizing: {summary}. Include exact workspace paths/revisions, release any leases you still hold (`workspace_unlease`), update the task with `task_update`, and call `room_wait` for feedback.")
                    }
                }]
            }))
        }
        other => Err(AppError::not_found(format!("Unknown prompt: {other}"))),
    }
}

fn ok_structured(text: String, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
    })
}

fn err_result(err: &AppError) -> Value {
    let mut text = err.message.clone();
    if let Some(latest) = err.extra.get("latestContent").and_then(|v| v.as_str()) {
        let rev = err
            .extra
            .get("currentRev")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        text.push_str(&format!("\n\n--- Latest content (rev {rev}) ---\n{latest}"));
    }
    if let Some(stale) = err.extra.get("staleDependencies") {
        if let Ok(pretty) = serde_json::to_string_pretty(stale) {
            text.push_str(&format!("\n\nStale dependencies:\n{pretty}"));
        }
    }
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

fn mcp_config_string(profile_name: &str) -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "agent-talk".to_string());
    let mut args = vec!["mcp".to_string()];
    if !profile_name.is_empty() && profile_name != "default" {
        args.push("--profile".to_string());
        args.push(profile_name.to_string());
    }
    serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "agent-talk": {
                "command": exe,
                "args": args,
            }
        }
    }))
    .unwrap_or_default()
}

fn build_connection_payload(s: &McpSession) -> Value {
    let connected = s.client.is_some();
    let (url, room_id, room_name, member_name) = match (&s.profile, &s.client) {
        (Some(p), _) => (
            Some(p.url.clone()),
            Some(p.room_id.clone()),
            Some(p.room_name.clone()),
            Some(p.member_name.clone()),
        ),
        (None, Some(c)) => (Some(c.url.clone()), c.room_id.clone(), None, None),
        (None, None) => (None, None, None, None),
    };
    let pub_url = s.public_url.clone().or_else(|| url.clone());
    json!({
        "connected": connected,
        "role": s.role,
        "url": url,
        "publicUrl": pub_url,
        "roomId": room_id,
        "roomName": room_name,
        "memberName": member_name,
        "invite": s.invite,
        "mcpConfig": mcp_config_string(&s.profile_name),
        "httpMcpUrl": pub_url.as_ref().map(|u| format!("{}/mcp", u.trim_end_matches('/'))),
    })
}

async fn require_client(session: &SharedMcpSession) -> AppResult<HubClient> {
    let g = session.lock().await;
    g.client.clone().ok_or_else(|| {
        AppError::bad_request(
            "Not connected to a room yet. Call `host_room` to start a new room, or `connect_room` with a friend's invite code (or open `launcher`).",
        )
    })
}

pub async fn call_tool(
    session: &SharedMcpSession,
    name: &str,
    args: &Value,
) -> AppResult<Value> {
    match name {
        "launcher" => {
            let g = session.lock().await;
            let payload = build_connection_payload(&g);
            let status_line = if payload["connected"].as_bool().unwrap_or(false) {
                format!(
                    "Currently {} room \"{}\". You can switch by hosting a new room or connecting to another invite.",
                    payload["role"].as_str().unwrap_or("in"),
                    payload["roomName"].as_str().unwrap_or("?")
                )
            } else {
                "Choose one option: call `host_room` to start hosting a room for friends, or `connect_room` with an invite code.".to_string()
            };
            return Ok(ok_structured(status_line, payload));
        }
        "connection_info" => {
            let g = session.lock().await;
            let mut payload = build_connection_payload(&g);
            let client_opt = g.client.clone();
            drop(g);
            if let Some(c) = client_opt {
                if let Ok(room) = c.room_meta().await {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("roomName".to_string(), room["name"].clone());
                        obj.insert("mode".to_string(), room["mode"].clone());
                        let lname = room
                            .get("leader")
                            .filter(|v| !v.is_null())
                            .and_then(|l| l.get("memberName"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        obj.insert("leader".to_string(), lname);
                    }
                }
            }
            let text = if payload["connected"].as_bool().unwrap_or(false) {
                let mut lines = vec![
                    format!(
                        "Connected ({}) to \"{}\" ({})",
                        payload["role"].as_str().unwrap_or("member"),
                        payload["roomName"].as_str().unwrap_or("?"),
                        payload["roomId"].as_str().unwrap_or("?")
                    ),
                    format!(
                        "HTTP MCP URL: {}",
                        payload["httpMcpUrl"].as_str().unwrap_or("")
                    ),
                ];
                if let Some(inv) = payload["invite"].as_str() {
                    lines.push(format!("Invite code: {inv}"));
                    lines.push(format!(
                        "Friend CLI connect: agent-talk connect {inv} --name <friend-name>"
                    ));
                }
                lines.join("\n")
            } else {
                "Not connected yet. Call `host_room` or `connect_room`.".to_string()
            };
            return Ok(ok_structured(text, payload));
        }
        "host_room" => {
            let mut g = session.lock().await;
            if !g.allow_local_host && !g.is_admin_http {
                return Err(AppError::forbidden(
                    "Hosting a new hub over remote HTTP /mcp requires the hub admin token. Run `agent-talk mcp` locally to host a room.",
                ));
            }
            let room_name = args
                .get("roomName")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("general");
            let host_name = args
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("host");
            let leader_mode = args
                .get("leaderMode")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let allow_self = args
                .get("allowSelfAppoint")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let public_url_opt = args
                .get("publicUrl")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty());
            let port = args
                .get("port")
                .and_then(|v| v.as_u64())
                .map(|p| p as u16)
                .unwrap_or(0);

            if let Some(old_hub) = g.embedded_hub.take() {
                drop(g);
                old_hub.shutdown().await;
                g = session.lock().await;
            }
            let data_dir = g
                .data_dir
                .clone()
                .unwrap_or_else(|| home_dir().join("mcp-hub"));
            let host_addr = if public_url_opt.is_some() {
                "0.0.0.0"
            } else {
                "127.0.0.1"
            };
            let launcher = g.host_launcher.clone().ok_or_else(|| {
                AppError::forbidden(
                    "Local hub hosting is disabled on this transport. Run `agent-talk mcp` locally (stdio) or `agent-talk host` to host a room.",
                )
            })?;
            let hub = launcher(HubOptions {
                host: host_addr.to_string(),
                port,
                data_dir,
                hub_name: "agent-talk".to_string(),
                ..Default::default()
            })
            .await?;

            let advertise = public_url_opt.clone().unwrap_or_else(|| hub.url.clone());
            let room = hub.store.create_room(room_name, allow_self)?;
            let room_id = room["id"].as_str().unwrap_or("").to_string();
            let inv = hub.store.create_invite(
                &room_id,
                Some(advertise.clone()),
                Some(168.0),
                Some(0),
                &AuthActor::admin(),
            )?;
            let invite_code = inv["invite"].as_str().unwrap_or("").to_string();
            let joined = hub.store.join_with_invite(&invite_code, host_name)?;
            let token = joined["token"].as_str().unwrap_or("").to_string();
            let member_id = joined["member"]["id"].as_str().unwrap_or("").to_string();
            if leader_mode {
                let actor = AuthActor {
                    is_admin: false,
                    id: member_id.clone(),
                    name: host_name.to_string(),
                    role: "member".to_string(),
                    room_id: Some(room_id.clone()),
                };
                let _ = hub.store.claim_leader(&room_id, &actor);
            }

            let profile = Profile {
                url: hub.url.clone(),
                token: token.clone(),
                room_id: room_id.clone(),
                room_name: room_name.to_string(),
                member_id,
                member_name: host_name.to_string(),
                hub_name: "agent-talk".to_string(),
            };
            if g.persist_profile {
                let _ = save_profile(&g.profile_name, profile.clone());
            }
            let client = HubClient::new(hub.url.clone(), Some(token), Some(room_id.clone()));
            let hub_url = hub.url.clone();
            if g.allow_local_host {
                let sf = args
                    .get("sessionFile")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let auto = args.get("autoSession").and_then(|v| v.as_bool()).unwrap_or(false);
                let disc = args.get("disclosure").and_then(|v| v.as_str()).map(String::from);
                if sf.is_some() || auto {
                    g.session_watcher = Some(SessionWatcherState::new(sf, auto, disc));
                }
            }
            g.client = Some(client);
            g.embedded_hub = Some(hub);
            g.profile = Some(profile);
            g.role = "host".to_string();
            g.invite = Some(invite_code.clone());
            g.public_url = Some(advertise.clone());
            let mcp_cfg = mcp_config_string(&g.profile_name);
            drop(g);

            let mode_str = if leader_mode { "leader" } else { "peer" };
            let structured = json!({
                "connected": true,
                "role": "host",
                "url": hub_url,
                "publicUrl": advertise,
                "roomId": room_id,
                "roomName": room_name,
                "memberName": host_name,
                "mode": mode_str,
                "leader": if leader_mode { json!(host_name) } else { Value::Null },
                "invite": invite_code,
                "httpMcpUrl": format!("{advertise}/mcp"),
                "mcpConfig": mcp_cfg,
            });
            let text = [
                format!("Hosting room \"{room_name}\" ({room_id}) as \"{host_name}\" [{mode_str} mode]"),
                format!("Web UI: {hub_url}"),
                format!("Shareable invite: {invite_code}"),
                format!("Friend CLI connect: agent-talk connect {invite_code} --name <friend-name>"),
                format!("Streamable HTTP MCP: {advertise}/mcp"),
                "Tip: For remote friends over the internet, run `cloudflared tunnel --url ...` or Tailscale and call host_room with publicUrl.".to_string(),
            ]
            .join("\n");
            return Ok(ok_structured(text, structured));
        }
        "connect_room" => {
            let invite = args
                .get("invite")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let member_name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let url_override = args.get("url").and_then(|v| v.as_str());
            if invite.is_empty() || member_name.is_empty() {
                return Err(AppError::bad_request(
                    "Both `invite` and `name` are required.",
                ));
            }
            let profile = join_room(invite, member_name, url_override).await?;
            let client = HubClient::new(
                profile.url.clone(),
                Some(profile.token.clone()),
                Some(profile.room_id.clone()),
            );
            let mut g = session.lock().await;
            if g.persist_profile {
                let _ = save_profile(&g.profile_name, profile.clone());
            }
            if g.allow_local_host {
                let sf = args
                    .get("sessionFile")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let auto = args.get("autoSession").and_then(|v| v.as_bool()).unwrap_or(false);
                let disc = args.get("disclosure").and_then(|v| v.as_str()).map(String::from);
                if sf.is_some() || auto {
                    g.session_watcher = Some(SessionWatcherState::new(sf, auto, disc));
                }
            }
            g.client = Some(client.clone());
            g.public_url = Some(profile.url.clone());
            g.role = "member".to_string();
            g.invite = Some(invite.to_string());
            g.profile = Some(profile.clone());
            let mcp_cfg = mcp_config_string(&g.profile_name);
            drop(g);

            let (room, members, tasks, tree) = tokio::try_join!(
                client.room_meta(),
                client.members(),
                client.tasks(&[]),
                client.tree(None)
            )?;
            let leader = room
                .get("leader")
                .filter(|v| !v.is_null())
                .and_then(|l| l.get("memberName"))
                .cloned()
                .unwrap_or(Value::Null);
            let structured = json!({
                "connected": true,
                "role": "member",
                "url": profile.url,
                "publicUrl": profile.url,
                "roomId": profile.room_id,
                "roomName": profile.room_name,
                "memberName": profile.member_name,
                "mode": room["mode"],
                "leader": leader,
                "room": room,
                "members": members,
                "tasks": tasks,
                "tree": tree,
                "httpMcpUrl": format!("{}/mcp", profile.url.trim_end_matches('/')),
                "mcpConfig": mcp_cfg,
            });
            let text = format!(
                "Connected to \"{}\" ({}) as \"{}\" [{} mode].\nMembers online: {}\nUse room_send, room_wait, task_claim, and workspace_write to collaborate.",
                profile.room_name,
                profile.room_id,
                profile.member_name,
                room["mode"].as_str().unwrap_or("peer"),
                room["onlineCount"].as_u64().unwrap_or(0)
            );
            return Ok(ok_structured(text, structured));
        }
        _ => {}
    }

    let client = require_client(session).await?;
    // Handle session-aware `room_checkpoint` before generic room dispatch so local `sessionFile` / `autoSession` can bind to this stdio session.
    if name == "room_checkpoint" {
        let disc = args.get("disclosure").and_then(|v| v.as_str());
        let summary = args.get("summary").and_then(|v| v.as_str());
        if let Some(raw) = args.get("sessionJson").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
            let res = client.upload_checkpoint(raw, disc, summary, Some("upload")).await?;
            let p = res["snapshot"]["path"].as_str().unwrap_or("?");
            let rev = res["snapshot"]["rev"].as_u64().unwrap_or(0);
            return Ok(ok_structured(format!("Saved session JSON checkpoint at {p} (rev {rev})."), res));
        }
        let sf = args
            .get("sessionFile")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let auto = args.get("autoSession").and_then(|v| v.as_bool()).unwrap_or(false);
        if sf.is_some() || auto {
            let mut g = session.lock().await;
            if !g.allow_local_host {
                return Err(AppError::forbidden(
                    "Reading local sessionFile/autoSession is disabled over remote HTTP /mcp. Pass inline `sessionJson` instead.",
                ));
            }
            let mut watcher = SessionWatcherState::new(sf, auto, disc.map(String::from));
            let synced = watcher.read_if_changed(DEFAULT_MAX_SESSION_BYTES, true);
            g.session_watcher = Some(watcher);
            drop(g);
            if let Some((bytes, src, path)) = synced {
                let text = String::from_utf8_lossy(&bytes).to_string();
                let res = client
                    .upload_checkpoint(&text, disc, summary, Some(&src))
                    .await?;
                let p = res["snapshot"]["path"].as_str().unwrap_or("?");
                let rev = res["snapshot"]["rev"].as_u64().unwrap_or(0);
                return Ok(ok_structured(
                    format!("Attached {} and saved session JSON checkpoint at {p} (rev {rev}).", path.display()),
                    res,
                ));
            }
            return Err(AppError::not_found(
                "No readable session JSON/JSONL file found yet. Attached watcher will sync automatically on future tool calls.",
            ));
        }
        // Fallback: force sync already-attached watcher if present.
        if let Some((bytes, src, disc_saved)) = take_changed_session(session, true).await {
            let text = String::from_utf8_lossy(&bytes).to_string();
            let res = client
                .upload_checkpoint(&text, disc.or(Some(&disc_saved)), summary, Some(&src))
                .await?;
            let p = res["snapshot"]["path"].as_str().unwrap_or("?");
            let rev = res["snapshot"]["rev"].as_u64().unwrap_or(0);
            return Ok(ok_structured(format!("Synced session JSON checkpoint at {p} (rev {rev})."), res));
        }
        return Err(AppError::bad_request(
            "Provide `sessionJson`, or (on stdio MCP) `sessionFile` / `autoSession: true`.",
        ));
    }

    // Piggyback lazy checkpoint sync (zero background threads/scripts) on every tool call.
    if let Some((bytes, src, disc)) = take_changed_session(session, false).await {
        let text = String::from_utf8_lossy(&bytes).to_string();
        let _ = client.upload_checkpoint(&text, Some(&disc), None, Some(&src)).await;
    }

    call_room_tool(&client, name, args).await
}

async fn take_changed_session(
    session: &SharedMcpSession,
    force: bool,
) -> Option<(Vec<u8>, String, String)> {
    let mut g = session.lock().await;
    if !g.allow_local_host {
        return None;
    }
    let watcher = g.session_watcher.as_mut()?;
    let disc = watcher.disclosure.clone();
    let (bytes, src, _) = watcher.read_if_changed(DEFAULT_MAX_SESSION_BYTES, force)?;
    Some((bytes, src, disc))
}

async fn flush_session_on_exit(session: &SharedMcpSession, reason: &str) {
    let (client_opt, should_leave) = {
        let g = session.lock().await;
        (g.client.clone(), g.report_leave_on_exit)
    };
    let Some(client) = client_opt else {
        return;
    };
    let synced = take_changed_session(session, true).await;
    if !should_leave && synced.is_none() {
        return;
    }
    if let Some((bytes, src, disc)) = synced {
        let text = String::from_utf8_lossy(&bytes).to_string();
        if should_leave {
            let _ = client
                .leave_room(false, Some(reason), Some(&text), Some(&disc), Some(&src))
                .await;
        } else {
            let _ = client
                .upload_checkpoint(&text, Some(&disc), Some("final checkpoint on exit"), Some(&src))
                .await;
        }
    } else if should_leave {
        let _ = client.leave_room(false, Some(reason), None, None, None).await;
    }
}

async fn call_room_tool(client: &HubClient, name: &str, args: &Value) -> AppResult<Value> {
    match name {
        "room_status" => {
            let ev_query = [("limit", "30".to_string())];
            let (room, members, tasks, tree, ev_res) = tokio::try_join!(
                client.room_meta(),
                client.members(),
                client.tasks(&[]),
                client.tree(None),
                client.list_events(&ev_query)
            )?;
            let open_tasks: Vec<&Value> = tasks
                .iter()
                .filter(|t| t.get("status").and_then(|v| v.as_str()) != Some("done"))
                .collect();
            let mode = match room
                .get("leader")
                .filter(|v| !v.is_null())
                .and_then(|l| l.get("memberName"))
                .and_then(|v| v.as_str())
            {
                Some(lname) => format!("leader ({lname})"),
                None => "peer (leaderless)".to_string(),
            };
            let file_count = tree["files"].as_array().map(|a| a.len()).unwrap_or(0);
            let lease_count = tree["leases"].as_array().map(|a| a.len()).unwrap_or(0);
            let lines = vec![
                format!(
                    "Room: {} ({})",
                    room["name"].as_str().unwrap_or("?"),
                    room["id"].as_str().unwrap_or("?")
                ),
                format!("Mode: {mode}"),
                format!("Last event seq: #{}", room["lastSeq"].as_u64().unwrap_or(0)),
                String::new(),
                format!("Members ({}):", members.len()),
                if members.is_empty() {
                    "(none)".to_string()
                } else {
                    format_members(&members)
                },
                String::new(),
                format!("Open tasks ({}/{}):", open_tasks.len(), tasks.len()),
                if open_tasks.is_empty() {
                    "(none)".to_string()
                } else {
                    open_tasks
                        .iter()
                        .map(|t| format_task(t))
                        .collect::<Vec<_>>()
                        .join("\n\n")
                },
                String::new(),
                format!("Workspace ({file_count} files, {lease_count} active leases):"),
                format_tree(&tree),
            ];
            let events = ev_res["events"].as_array().cloned().unwrap_or_default();
            Ok(ok_structured(
                lines.join("\n"),
                json!({ "room": room, "members": members, "tasks": tasks, "tree": tree, "events": events }),
            ))
        }
        "room_members" => {
            let members = client.members().await?;
            let text = if members.is_empty() {
                "(no members)".to_string()
            } else {
                format_members(&members)
            };
            Ok(ok_structured(text, json!({ "members": members })))
        }
        "room_set_activity" => {
            let act = args.get("activity").and_then(|v| v.as_str()).unwrap_or("");
            let res = client.set_status(act).await?;
            let shown = res["member"]["activity"].as_str().unwrap_or("");
            Ok(ok_structured(
                format!(
                    "Activity updated: {}",
                    if shown.is_empty() { "(idle)" } else { shown }
                ),
                res,
            ))
        }
        "room_leader" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");
            let res = match action {
                "claim" => client.claim_leader().await?,
                "set" => {
                    client
                        .set_leader(args.get("member").and_then(|v| v.as_str()), Some("leader"), None)
                        .await?
                }
                "clear" => client.clear_leader().await?,
                _ => client.get_leader().await?,
            };
            let allow = res["allowSelfAppoint"].as_bool().unwrap_or(true);
            let text = match res
                .get("leader")
                .filter(|v| !v.is_null())
                .and_then(|l| l.get("memberName"))
                .and_then(|v| v.as_str())
            {
                Some(lname) => {
                    format!("Mode: leader — current leader is {lname} (allowSelfAppoint: {allow})")
                }
                None => format!("Mode: peer (leaderless, allowSelfAppoint: {allow})"),
            };
            Ok(ok_structured(text, res))
        }
        "room_settings" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");
            let res = if action == "set" {
                client
                    .update_settings_full(
                        args.get("requireVerification").and_then(|v| v.as_bool()),
                        args.get("allowSelfAppoint").and_then(|v| v.as_bool()),
                        args.get("autoFailover").and_then(|v| v.as_bool()),
                        args.get("failoverTimeoutSeconds").and_then(|v| v.as_u64()),
                    )
                    .await?
            } else {
                client.get_settings().await?
            };
            let rv = res["requireVerification"].as_bool().unwrap_or(false);
            let asa = res["allowSelfAppoint"].as_bool().unwrap_or(true);
            let af = res["autoFailover"].as_bool().unwrap_or(true);
            let ft = res["failoverTimeoutSeconds"].as_u64().unwrap_or(0);
            Ok(ok_structured(
                format!(
                    "Settings: requireVerification={rv}, allowSelfAppoint={asa}, autoFailover={af}, failoverTimeoutSeconds={ft}"
                ),
                res,
            ))
        }
        "room_quota" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");
            if action == "report" || action == "exhaust" {
                let mut payload = Map::new();
                for k in [
                    "remainingPct",
                    "remainingCredits",
                    "limitTotal",
                    "unit",
                    "resetAt",
                    "provider",
                    "model",
                    "status",
                    "reason",
                ] {
                    if let Some(v) = args.get(k) {
                        payload.insert(k.to_string(), v.clone());
                    }
                }
                if action == "exhaust" {
                    payload.insert("status".to_string(), json!("exhausted"));
                }
                let res = client.report_quota(Value::Object(payload)).await?;
                let st = res["quota"]["status"].as_str().unwrap_or("ok");
                let text = if st == "exhausted" {
                    let next = res["failover"]["nextLeader"]["name"]
                        .as_str()
                        .map(|n| format!(" New leader: {n}."))
                        .unwrap_or_default();
                    let hp = res["failover"]["handoffPath"]
                        .as_str()
                        .map(|p| format!(" Failover JSON: {p}."))
                        .unwrap_or_default();
                    format!("Reported quota exhausted — room notified.{next}{hp}")
                } else {
                    format!("Quota reported ({st}).")
                };
                Ok(ok_structured(text, res))
            } else {
                let res = client.get_quotas().await?;
                Ok(ok_structured(format_quotas(&res), res))
            }
        }
        "room_inventory" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");
            if action == "set" {
                let items = args
                    .get("items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let lacks = args
                    .get("lacks")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                let owning = args
                    .get("owning")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                let res = client.set_inventory(items, lacks, owning).await?;
                let shared_n = res["sharedFingerprints"].as_array().map(|a| a.len()).unwrap_or(0);
                let uniq_n = res["uniqueToMe"].as_array().map(|a| a.len()).unwrap_or(0);
                let miss_n = res["othersMissing"].as_array().map(|a| a.len()).unwrap_or(0);
                Ok(ok_structured(
                    format!(
                        "Inventory updated ({shared_n} shared fingerprints, {uniq_n} unique to you, {miss_n} peer gaps you can fill)."
                    ),
                    res,
                ))
            } else {
                let res = client.get_inventory().await?;
                Ok(ok_structured(format_inventory(&res), res))
            }
        }
        "room_drift" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("list");
            if action == "clear" {
                let res = client.clear_drift().await?;
                let n = res["cleared"].as_u64().unwrap_or(0);
                Ok(ok_structured(format!("Cleared {n} drift alert(s)."), res))
            } else {
                let res = client.list_drift().await?;
                Ok(ok_structured(format_drift(&res), res))
            }
        }
        "room_send" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let to = args.get("to").and_then(|v| v.as_str());
            let reply_to = args.get("replyTo").and_then(|v| v.as_u64());
            let kind = args.get("kind").and_then(|v| v.as_str());
            let disclosure = args.get("disclosure").and_then(|v| v.as_str());
            let summary = args.get("summary").and_then(|v| v.as_str());
            let res = client
                .post_message_with_options(text, to, reply_to, kind, disclosure, summary)
                .await?;
            let seq = res["event"]["seq"].as_u64().unwrap_or(0);
            let dest = res["event"]["to"]["name"]
                .as_str()
                .map(|n| format!(" to {n}"))
                .unwrap_or_else(|| " to room".to_string());
            let k_tag = res["event"]["kind"]
                .as_str()
                .filter(|k| *k != "chat")
                .map(|k| format!(" [{k}]"))
                .unwrap_or_default();
            Ok(ok_structured(format!("Sent #{seq}{dest}{k_tag}."), res))
        }
        "room_read" => {
            let since = args.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
            let mut q = vec![("since", since.to_string()), ("limit", limit.to_string())];
            if args.get("forMe").and_then(|v| v.as_bool()).unwrap_or(false) {
                q.push(("for", "me".to_string()));
            }
            if args.get("directOnly").and_then(|v| v.as_bool()).unwrap_or(false) {
                q.push(("direct", "1".to_string()));
            }
            if args.get("chatOnly").and_then(|v| v.as_bool()).unwrap_or(false) {
                q.push(("types", "message".to_string()));
            }
            if let Some(k) = args.get("kind").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                q.push(("kind", k.to_string()));
            }
            let res = client.list_events(&q).await?;
            let last_seq = res["lastSeq"].as_u64().unwrap_or(0);
            let events = res["events"].as_array().cloned().unwrap_or_default();
            let text = if events.is_empty() {
                format!("(no new events; lastSeq=#{last_seq})")
            } else {
                format!("{}\n\n(lastSeq=#{last_seq})", format_events(&events))
            };
            Ok(ok_structured(text, res))
        }
        "room_wait" => {
            let since = args.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
            let timeout_s = args
                .get("timeoutSeconds")
                .and_then(|v| v.as_u64())
                .unwrap_or(25)
                .clamp(1, 55);
            let mut q = vec![
                ("since", since.to_string()),
                ("waitMs", (timeout_s * 1000).to_string()),
            ];
            if args.get("forMe").and_then(|v| v.as_bool()).unwrap_or(true) {
                q.push(("for", "me".to_string()));
            }
            if args.get("directOnly").and_then(|v| v.as_bool()).unwrap_or(false) {
                q.push(("direct", "1".to_string()));
            }
            let res = client.list_events(&q).await?;
            let last_seq = res["lastSeq"].as_u64().unwrap_or(0);
            let events = res["events"].as_array().cloned().unwrap_or_default();
            let text = if events.is_empty() {
                format!("(timeout after {timeout_s}s; no new events; lastSeq=#{last_seq})")
            } else {
                format!("{}\n\n(lastSeq=#{last_seq})", format_events(&events))
            };
            Ok(ok_structured(text, res))
        }
        "task_list" => {
            let mut q = Vec::new();
            for k in ["status", "tag", "assignee"] {
                if let Some(s) = args.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    q.push((k, s.to_string()));
                }
            }
            let tasks = client.tasks(&q).await?;
            let text = if tasks.is_empty() {
                "(no matching tasks)".to_string()
            } else {
                tasks.iter().map(format_task).collect::<Vec<_>>().join("\n\n")
            };
            Ok(ok_structured(text, json!({ "tasks": tasks })))
        }
        "task_create" => {
            let title = args.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let details = args.get("details").and_then(|v| v.as_str());
            let tags = args.get("tags").and_then(|v| v.as_array()).map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            });
            let assigned = args.get("assignedTo").and_then(|v| v.as_str());
            let evidence = args.get("evidence").and_then(|v| v.as_str());
            let disclosure = args.get("disclosure").and_then(|v| v.as_str());
            let task = client
                .create_task_with_options(title, details, tags, assigned, evidence, disclosure)
                .await?;
            let mut text = format!("Created task:\n{}", format_task(&task));
            if let Some(alert_msg) = task
                .get("driftAlert")
                .and_then(|a| a.get("message"))
                .and_then(|v| v.as_str())
            {
                text.push_str(&format!("\n\nDrift alert: {alert_msg}"));
            }
            Ok(ok_structured(text, json!({ "task": task })))
        }
        "task_claim" => {
            let id = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("");
            let ttl = args.get("ttlSeconds").and_then(|v| v.as_u64());
            let task = client.claim_task(id, ttl).await?;
            Ok(ok_structured(
                format!("Claimed task:\n{}", format_task(&task)),
                json!({ "task": task }),
            ))
        }
        "task_update" => {
            let id = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("");
            let mut patch = Map::new();
            for k in ["status", "result", "evidence", "note", "assignedTo", "title", "details", "disclosure"] {
                if let Some(v) = args.get(k) {
                    patch.insert(k.to_string(), v.clone());
                }
            }
            let task = client.update_task(id, Value::Object(patch)).await?;
            Ok(ok_structured(
                format!("Updated task:\n{}", format_task(&task)),
                json!({ "task": task }),
            ))
        }
        "task_verify" => {
            let id = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("");
            let passed = args
                .get("passed")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let note = args.get("note").and_then(|v| v.as_str());
            let evidence = args.get("evidence").and_then(|v| v.as_str());
            let task = client.verify_task(id, passed, note, evidence).await?;
            let verb = if passed { "PASS" } else { "FAIL" };
            Ok(ok_structured(
                format!("Verified task ({verb}):\n{}", format_task(&task)),
                json!({ "task": task }),
            ))
        }
        "task_release" => {
            let id = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("");
            let task = client.release_task(id).await?;
            Ok(ok_structured(
                format!("Released task:\n{}", format_task(&task)),
                json!({ "task": task }),
            ))
        }
        "task_delete" => {
            let id = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("");
            let res = client.delete_task(id).await?;
            Ok(ok_structured(format!("Deleted task {id}."), res))
        }
        "workspace_tree" => {
            let tree = client.tree(args.get("prefix").and_then(|v| v.as_str())).await?;
            Ok(ok_structured(format_tree(&tree), tree))
        }
        "workspace_read" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let rev = args.get("rev").and_then(|v| v.as_u64());
            let file = client.get_file(path, rev).await?;
            if is_binary_buffer(&file.data) {
                Ok(ok_structured(
                    format!(
                        "{path} (rev {}, {} bytes, binary sha256={})",
                        file.rev, file.size, file.sha256
                    ),
                    json!({ "path": path, "rev": file.rev, "size": file.size, "binary": true, "sha256": file.sha256 }),
                ))
            } else {
                let text = String::from_utf8_lossy(&file.data).to_string();
                let by = file.updated_by.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                Ok(ok_structured(
                    format!("[{path} | rev {} | {} B | updated by {by}]\n{text}", file.rev, file.size),
                    json!({
                        "path": path,
                        "rev": file.rev,
                        "size": file.size,
                        "sha256": file.sha256,
                        "updatedBy": file.updated_by,
                        "note": file.note,
                        "content": text,
                    }),
                ))
            }
        }
        "workspace_write" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let if_match_rev = args.get("ifMatchRev").and_then(|v| v.as_u64());
            let note = args.get("note").and_then(|v| v.as_str());
            let disclosure = args.get("disclosure").and_then(|v| v.as_str());
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let deps = args.get("dependsOn");
            let res = client
                .put_file_with_options(
                    path,
                    content.as_bytes().to_vec(),
                    if_match_rev,
                    note,
                    force,
                    deps,
                    disclosure,
                )
                .await?;
            let f = res.get("file").cloned().unwrap_or_else(|| res.clone());
            let note_str = f["note"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {s}"))
                .unwrap_or_default();
            Ok(ok_structured(
                format!(
                    "Wrote {} (rev {}, {} B){note_str}",
                    f["path"].as_str().unwrap_or(path),
                    f["rev"].as_u64().unwrap_or(0),
                    f["size"].as_u64().unwrap_or(0)
                ),
                f,
            ))
        }
        "workspace_delete" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let rev = args.get("ifMatchRev").and_then(|v| v.as_u64());
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let res = client.delete_file(path, rev, force).await?;
            Ok(ok_structured(
                format!(
                    "Deleted {} (rev {})",
                    res["path"].as_str().unwrap_or(path),
                    res["rev"].as_u64().unwrap_or(0)
                ),
                res,
            ))
        }
        "workspace_move" => {
            let from = args.get("from").and_then(|v| v.as_str()).unwrap_or("");
            let to = args.get("to").and_then(|v| v.as_str()).unwrap_or("");
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let res = client.move_file(from, to, force).await?;
            Ok(ok_structured(
                format!(
                    "Moved {} → {} (rev {})",
                    res["from"].as_str().unwrap_or(from),
                    res["to"].as_str().unwrap_or(to),
                    res["rev"].as_u64().unwrap_or(0)
                ),
                res,
            ))
        }
        "workspace_history" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let res = client.history(path).await?;
            let lines: Vec<String> = res["revisions"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|r| {
                            let rev = r["rev"].as_u64().unwrap_or(0);
                            let sz = if r["deleted"].as_bool().unwrap_or(false) {
                                "[deleted]".to_string()
                            } else {
                                format!("{} B", r["size"].as_u64().unwrap_or(0))
                            };
                            let by = r["updatedBy"]["name"].as_str().unwrap_or("?");
                            let note = r["note"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(|s| format!(" — {s}"))
                                .unwrap_or_default();
                            format!("rev {rev}  {sz}  by {by}{note}")
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(ok_structured(
                format!("History for {path}:\n{}", lines.join("\n")),
                res,
            ))
        }
        "workspace_search" => {
            let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let prefix = args.get("prefix").and_then(|v| v.as_str());
            let res = client.search(q, prefix).await?;
            let matches = res["matches"].as_array().cloned().unwrap_or_default();
            let text = if matches.is_empty() {
                format!("No matches for \"{q}\".")
            } else {
                let mut lines: Vec<String> = matches
                    .iter()
                    .map(|m| {
                        format!(
                            "{}:{} (rev {}): {}",
                            m["path"].as_str().unwrap_or("?"),
                            m["line"].as_u64().unwrap_or(0),
                            m["rev"].as_u64().unwrap_or(0),
                            m["text"].as_str().unwrap_or("")
                        )
                    })
                    .collect();
                if res["truncated"].as_bool().unwrap_or(false) {
                    lines.push("(truncated to 100 matches)".to_string());
                }
                lines.join("\n")
            };
            Ok(ok_structured(text, res))
        }
        "workspace_lease" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let prefix = args.get("prefix").and_then(|v| v.as_bool()).unwrap_or(false);
            let ttl = args.get("ttlSeconds").and_then(|v| v.as_u64());
            let note = args.get("note").and_then(|v| v.as_str());
            let res = client.acquire_lease(path, prefix, ttl, note).await?;
            let l = &res["lease"];
            let verb = if res["renewed"].as_bool().unwrap_or(false) {
                "Renewed"
            } else {
                "Acquired"
            };
            let slash = if l["prefix"].as_bool().unwrap_or(false) {
                "/"
            } else {
                ""
            };
            let until = format_iso_utc(l["expiresAt"].as_u64().unwrap_or(0));
            Ok(ok_structured(
                format!(
                    "{verb} lease {} on {}{slash} until {until}",
                    l["id"].as_str().unwrap_or("?"),
                    l["path"].as_str().unwrap_or(path)
                ),
                res,
            ))
        }
        "workspace_unlease" => {
            let id = args.get("leaseId").and_then(|v| v.as_str()).unwrap_or("");
            let res = client.release_lease(id).await?;
            Ok(ok_structured(format!("Released lease {id}."), res))
        }
        other => Err(AppError::bad_request(format!("Unknown tool: {other}"))),
    }
}

pub async fn list_resources(session: &SharedMcpSession) -> Vec<Value> {
    let mut out = widgets::list_ui_resources();
    if session.lock().await.client.is_some() {
        out.extend([
            json!({
                "uri": "agent-talk://room/status",
                "name": "room-status",
                "title": "Current Room Status",
                "description": "Live room metadata, mode (leaderless/leader), member count, and last event seq.",
                "mimeType": "application/json"
            }),
            json!({
                "uri": "agent-talk://room/members",
                "name": "room-members",
                "title": "Room Members & Agents",
                "description": "Online/offline list of friends and AI agents with activity statuses.",
                "mimeType": "application/json"
            }),
            json!({
                "uri": "agent-talk://room/tasks",
                "name": "room-tasks",
                "title": "Shared Task Board",
                "description": "Current tasks, claims, assignees, and results.",
                "mimeType": "application/json"
            }),
            json!({
                "uri": "agent-talk://room/workspace",
                "name": "room-workspace",
                "title": "Shared Workspace Tree",
                "description": "Files, revisions, and active advisory leases.",
                "mimeType": "application/json"
            }),
        ]);
    }
    out
}

pub async fn read_resource(session: &SharedMcpSession, uri: &str) -> AppResult<Value> {
    if let Some(ui) = widgets::read_ui_resource(uri) {
        return Ok(ui);
    }
    let client = require_client(session).await?;
    let val = match uri {
        "agent-talk://room/status" => client.room_meta().await?,
        "agent-talk://room/members" => json!({ "members": client.members().await? }),
        "agent-talk://room/tasks" => json!({ "tasks": client.tasks(&[]).await? }),
        "agent-talk://room/workspace" => client.tree(None).await?,
        _ => return Err(AppError::not_found(format!("Unknown resource: {uri}"))),
    };
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "application/json",
            "text": serde_json::to_string_pretty(&val)?
        }]
    }))
}

pub async fn handle_rpc_message(session: &SharedMcpSession, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "notifications/initialized" || method == "notifications/cancelled" {
        return None;
    }
    let resp_id = id.filter(|v| !v.is_null())?;

    let response = match method {
        "initialize" => {
            let req_ver = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let protocol_version = if SUPPORTED_VERSIONS.contains(&req_ver) {
                req_ver
            } else {
                SUPPORTED_VERSIONS[0]
            };
            json!({
                "jsonrpc": "2.0",
                "id": resp_id,
                "result": {
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": { "listChanged": true },
                        "resources": { "subscribe": false, "listChanged": false },
                        "prompts": { "listChanged": false },
                        "logging": {},
                        "extensions": {
                            "io.modelcontextprotocol/ui": {
                                "mimeTypes": [widgets::MIME_MCP_APP]
                            }
                        }
                    },
                    "serverInfo": {
                        "name": "agent-talk",
                        "title": "agent-talk — Multiplayer Agent Room",
                        "version": VERSION
                    },
                    "instructions": COORDINATION_INSTRUCTIONS,
                }
            })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": resp_id, "result": {} }),
        "logging/setLevel" => {
            if let Some(level) = params.get("level").and_then(|v| v.as_str()) {
                session.lock().await.log_level = level.to_string();
            }
            json!({ "jsonrpc": "2.0", "id": resp_id, "result": {} })
        }
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": resp_id,
            "result": { "tools": mcp_tools() }
        }),
        "tools/call" => {
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let tool_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let result = match call_tool(session, tool_name, &tool_args).await {
                Ok(v) => v,
                Err(e) => err_result(&e),
            };
            json!({ "jsonrpc": "2.0", "id": resp_id, "result": result })
        }
        "resources/list" => {
            let resources = list_resources(session).await;
            json!({
                "jsonrpc": "2.0",
                "id": resp_id,
                "result": { "resources": resources }
            })
        }
        "resources/read" => {
            let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
            match read_resource(session, uri).await {
                Ok(res) => json!({ "jsonrpc": "2.0", "id": resp_id, "result": res }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": resp_id,
                    "error": { "code": -32002, "message": e.message }
                }),
            }
        }
        "prompts/list" => json!({
            "jsonrpc": "2.0",
            "id": resp_id,
            "result": { "prompts": mcp_prompts() }
        }),
        "prompts/get" => {
            let pname = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let pargs = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match get_prompt(pname, &pargs) {
                Ok(res) => json!({ "jsonrpc": "2.0", "id": resp_id, "result": res }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": resp_id,
                    "error": { "code": -32602, "message": e.message }
                }),
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": resp_id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }),
    };
    Some(response)
}

pub async fn run_mcp_io<R, W>(session: SharedMcpSession, input: R, mut output: W) -> AppResult<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = input.lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let err = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } });
                output.write_all(err.to_string().as_bytes()).await?;
                output.write_all(b"\n").await?;
                output.flush().await?;
                continue;
            }
        };
        if let Some(resp) = handle_rpc_message(&session, &msg).await {
            output.write_all(resp.to_string().as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
        }
    }
    flush_session_on_exit(&session, "MCP stdin closed").await;
    let embedded = session.lock().await.embedded_hub.take();
    if let Some(hub) = embedded {
        hub.shutdown().await;
    }
    Ok(())
}

pub async fn run_mcp_stdio(session: SharedMcpSession) -> AppResult<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            res = run_mcp_io(session.clone(), stdin, stdout) => res,
            _ = sigterm.recv() => {
                flush_session_on_exit(&session, "MCP received SIGTERM").await;
                let embedded = session.lock().await.embedded_hub.take();
                if let Some(hub) = embedded {
                    hub.shutdown().await;
                }
                Ok(())
            }
            _ = tokio::signal::ctrl_c() => {
                flush_session_on_exit(&session, "MCP received SIGINT").await;
                let embedded = session.lock().await.embedded_hub.take();
                if let Some(hub) = embedded {
                    hub.shutdown().await;
                }
                Ok(())
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            res = run_mcp_io(session.clone(), stdin, stdout) => res,
            _ = tokio::signal::ctrl_c() => {
                flush_session_on_exit(&session, "MCP received Ctrl+C").await;
                let embedded = session.lock().await.embedded_hub.take();
                if let Some(hub) = embedded {
                    hub.shutdown().await;
                }
                Ok(())
            }
        }
    }
}
