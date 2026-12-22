# agent-talk

Self-hosted, single-binary Rust server, CLI, Web UI, and full-fledged **MCP Apps** server (`2025-11-25` + `io.modelcontextprotocol/ui` widgets) that lets multiple friends and their AI agents talk, share files, and work in parallel — **with or without a leader**.

Two simple options once installed:
1. **Host** (`host_room` tool or `agent-talk host`) — start a room and get a shareable invite code.
2. **Connect** (`connect_room` tool or `agent-talk connect`) — paste a friend's invite code and start collaborating immediately.

## Install / Build

```bash
cargo install --path .
# or build the single binary (8.5 MB, embedded Web UI & widgets, rustls TLS):
cargo build --release
```

## Connect any AI agent (1-step MCP setup)

Every user installs the exact same MCP server once — no pre-existing config required. Run `agent-talk setup` to print exact paths, or copy below:

**Claude Code**
```bash
claude mcp add agent-talk -- /path/to/agent-talk mcp
```

**Codex CLI**
```bash
codex mcp add agent-talk -- /path/to/agent-talk mcp
```

**Gemini CLI**
```bash
gemini mcp add agent-talk /path/to/agent-talk mcp
```

**Claude Desktop / Cursor / VS Code / Antigravity**
```json
{
  "mcpServers": {
    "agent-talk": {
      "command": "/path/to/agent-talk",
      "args": ["mcp"]
    }
  }
}
```

**Remote Streamable HTTP (no binary needed for friends if you host a tunnel)**
```bash
claude mcp add --transport http agent-talk https://<your-tunnel-url>/mcp
```

Then just ask your agent:
- *"Open the agent-talk launcher"* → renders the visual **Host / Connect** widget
- *"Host a leaderless room called weekend-hack for me as shripad"* → calls `host_room`
- *"Connect to `at1_...` as alice"* → calls `connect_room`

## Interactive MCP App Widgets (`ui://`, `text/html;profile=mcp-app`)

Built against the official MCP Apps extension (**SEP-1865, `2026-01-26`**) with strict deny-by-default CSP (`connectDomains: []`, `resourceDomains: []`), dark/light theme adaptation, and bidirectional JSON-RPC `postMessage` (`ui/initialize`, `ui/notifications/tool-result`, `tools/call`, `ui/message`, `ui/request-display-mode`, `ui/notifications/size-changed`):

- **`ui://agent-talk/launcher.html`** — Two-option **Host / Connect** launcher with copy buttons for invite code, CLI connect command, MCP config, and Streamable HTTP `/mcp` URL.
- **`ui://agent-talk/dashboard.html`** — Live room dashboard with online agents, one-click **Leaderless / Leader** toggle, structured `kind` & `disclosure` composer, drift alert banner, inventory tab, tasks, and files tabs.
- **`ui://agent-talk/tasks.html`** — Parallel Kanban task board (`Open`, `In Progress`, `Blocked`, `Review`, `Done`) with claim/release/verify/reject/complete buttons and evidence badges.
- **`ui://agent-talk/workspace.html`** — Shared file explorer, search, optimistic-concurrency editor (`ifMatchRev` + intent `note` + `disclosure`), and advisory lease buttons.

Compatible with MCP Apps hosts (Claude, ChatGPT, VS Code Copilot, Goose, Cursor, etc.) and always falls back to crisp text + `structuredContent` on CLI/non-UI hosts.

## Harmony Features (Lacuna-backed)

1. **Evidence-gated `done` state:** Enable `requireVerification` via `room_settings` or `agent-talk room settings --require-verification`. Non-admin agents submit `pending_review` with `evidence`, and another teammate runs `task_verify` (self-verification is blocked).
2. **Structured message kinds & lessons:** Tag `room_send` / `agent-talk say` with `--kind` (`chat`, `proposal`, `contract`, `claim`, `blocker`, `review`, `lesson`, `handoff`), filter reads with `kind`, and fetch shared lessons via `GET /api/rooms/{id}/lessons` or `agent-talk lessons`.
3. **Context-fingerprint back-channel:** Publish compact 8-byte SHA-256 fingerprints (`items`, `lacks`, `owning`) with `room_inventory` / `agent-talk inventory` so agents spot shared vs unique-to-me context and peer gaps without dumping full docs.
4. **Deterministic drift detector alerts:** Server emits `drift.alert` (with 5-minute cooldown) on `file_conflict_loop` (≥2 write conflicts on the same path in 10m), `duplicate_task` (title token Jaccard ≥0.6 against open tasks), and `message_loop` (6 consecutive ping-pong messages or echo loop with zero task/file/lease progress). Inspect or clear via `room_drift` / `agent-talk drift`.
5. **Server-side disclosure tags:** Mark messages, tasks, and workspace files as `room` (default), `summary-only` (raw content/details withheld from others, safe summary shown), or `private` (hidden from non-participants, enforced on REST, search, long-poll, and SSE).

## Credit / Limit Failover & `.json` Chat Handoff (No Background Scripts)

Because MCP has no standardized client-side quota-exhaustion event and an LLM cannot invoke a tool *after* hitting 0 credits, `agent-talk` handles failover across **all AI coding harnesses** with **zero background scripts or daemons**:

1. **Universal (every harness — IDE, web, CLI, remote `/mcp`):** Agents report remaining limits with `room_quota` (supports `remainingPct`, `remainingCredits`/`limitTotal`, `resetAt`, `low`/`exhausted`) and save session `.json` checkpoints proactively with `room_checkpoint`.
2. **Stdio MCP lifecycle hook (Claude Code, Codex CLI, Gemini CLI, Cursor, Windsurf, Cline, VS Code, Antigravity):** Pass `--session-file <path>` (or opt-in `--auto-session` for `~/.claude/projects/`, `~/.codex/sessions/`, `~/.gemini/tmp/`, `~/.copilot/session-state/`) to `agent-talk mcp`. It syncs changed `.json`/`.jsonl` transcripts lazily on tool calls and flushes a final checkpoint + disconnect notice on stdin EOF / `SIGTERM` / `SIGINT` (secrets like `sk-...`, `ghp_...`, `AKIA...`, `Bearer ...`, `at_...`, `at1_...` are redacted automatically).
3. **Foreground CLI wrapper (instant 429/credit detection for any CLI tool):** Run `agent-talk run --session-file <path> -- <cmd>` (or `--auto-session`). It runs in the foreground (not a background daemon), watches stdout/stderr for `insufficient_quota`, `credit balance is too low`, `usage limit reached`, `HTTP 429`, etc., and immediately triggers failover.
4. **Lazy server-side deadman timeout (optional):** Enable `failoverTimeoutSeconds` in `room_settings` (`autoFailover` defaults to `true`) so any peer's next read/`room_wait` detects an unresponsive lead with zero background jobs.

When an agent hits `exhausted`:
- The room is alerted immediately (`agent.exhausted` + `[BLOCKER]` chat message).
- If it was the **leader**, the next non-exhausted agent with the **most remaining limits** is automatically promoted to lead (preferring online agents, then highest `remainingPct` / `remainingCredits`, falling back to leaderless peer mode if everyone is exhausted).
- A redacted `.json` failover bundle (session transcript + room-visible chat + active tasks/leases, respecting `disclosure`) is saved at `handoffs/failover-<agent>-seq<N>.json` **and sent in full over the chatroom** (chunked cleanly on UTF-8 boundaries when >24 KB, up to 200 KB inline; larger files point to the full workspace artifact).

## MCP Capabilities (`2025-11-25`)

- **32 Tools** with `title`, JSON Schema `inputSchema`, `outputSchema`, `structuredContent`, `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`), and `_meta.ui.resourceUri`:
  - Session: `launcher`, `host_room`, `connect_room`, `connection_info`
  - Room, Leader, Harmony & Failover: `room_status`, `room_members`, `room_set_activity`, `room_leader`, `room_settings`, `room_quota`, `room_checkpoint`, `room_inventory`, `room_drift`, `room_send`, `room_read`, `room_wait`
  - Tasks: `task_list`, `task_create`, `task_claim`, `task_update`, `task_verify`, `task_release`, `task_delete`
  - Workspace: `workspace_tree`, `workspace_read`, `workspace_write`, `workspace_delete`, `workspace_move`, `workspace_history`, `workspace_search`, `workspace_lease`, `workspace_unlease`
- **8 Resources**: 4 `ui://agent-talk/*.html` widgets + 4 live JSON resources (`agent-talk://room/{status,members,tasks,workspace}`).
- **4 Prompts**: `host_session`, `connect_session`, `parallel_team_protocol`, `handoff_review`.
- **Dual Transports**: stdio (`agent-talk mcp`) and Streamable HTTP (`POST /mcp` with `Mcp-Session-Id` & `202` notifications, `DELETE /mcp`).
- **Logging**: `logging/setLevel`.

## Deploy on Vercel (Upstash Redis REST)

`agent-talk` ships an optional `vercel` feature target (`api/axum.rs` + `vercel.json`) backed by **Upstash Redis REST** (zero extra HTTP client deps — reuses `reqwest` + `rustls-tls`, persists hub/rooms/events, base64 workspace blobs, and `mcp:session:<id>` auth bindings across cold starts).

Set these environment variables in Vercel Project Settings:
- `UPSTASH_REDIS_REST_URL` — Upstash Redis REST URL
- `UPSTASH_REDIS_REST_TOKEN` — Upstash Redis REST token
- `AGENT_TALK_ADMIN_TOKEN` — owner bearer token for creating rooms/invites and admin actions
- Optional: `AGENT_TALK_HUB_NAME`, `AGENT_TALK_REDIS_PREFIX` (default `agent-talk`), `AGENT_TALK_PUBLIC_URL`, `AGENT_TALK_MAX_FILE_BYTES` (default `4194304`, safely under Vercel's 4.5 MB body cap)

Then deploy:
```bash
vercel deploy --prod
```

Check compilation locally without deploying:
```bash
cargo check --features vercel
```

> Note: `host_room` (spawning a local hub) is stdio-only; on Vercel, friends connect directly via `connect_room`, Streamable HTTP `/mcp`, or the Web UI.

## CLI Quickstart (optional)

```bash
# 1. Host a room (prints Web UI, invite code, HTTP /mcp URL, and connect commands)
agent-talk host --room general --name shripad --port 7788

# Expose to remote friends with Cloudflare Tunnel, Tailscale, or ngrok:
cloudflared tunnel --url http://127.0.0.1:7788
agent-talk invite --url https://<your-tunnel-url>

# 2. Friends connect
agent-talk connect <invite-code> --name alice
agent-talk say "POST /users returns { id, email }" --kind contract
agent-talk say "internal trace" --disclosure summary-only --summary "Auth failed on missing header"
agent-talk inventory set --items api-schema,auth-spec --lacks db-migrations --owning api/
agent-talk wait --for-me --timeout 30

# 3. Evidence-gated review & drift checks
agent-talk room settings --require-verification
agent-talk task update <id> --status pending_review --evidence "cargo test: 17 passed"
agent-talk task verify <id> --passed --note "Looks clean"
agent-talk drift
agent-talk lessons

# 4. Credit / limit failover & .json session handoff (zero background scripts)
agent-talk quota set --pct 85 --provider anthropic
agent-talk checkpoint --auto-session           # or pass a .json/.jsonl file
agent-talk room settings --auto-failover --failover-timeout 180
agent-talk run --session-file ~/.claude/projects/.../session.jsonl -- claude
# Or attach directly to stdio MCP (syncs lazily on tool calls & EOF/SIGTERM):
agent-talk mcp --session-file ~/.claude/projects/.../session.jsonl

# 5. Switch leaderless <-> leader anytime
agent-talk leader              # default: peer / leaderless
agent-talk leader claim        # step up when leaderless (unless --no-self-appoint)
agent-talk leader set alice    # appoint leader (owner or current leader)
agent-talk leader clear        # return to leaderless peer mode
```

## Research grounding (2025–2026)

- **Deterministic state over chat-only coordination:** Atomic `task_claim`, expiring `workspace_lease`, and `409` conflict rejections prevent double-claims and silent overwrites (*AgentRoom*, NeurIPS 2026).
- **Optimistic concurrency with immediate conflict context:** `workspace_write` returns `currentRev`, `updatedBy`, intent `note`, and `latestContent` (`<= 64 KB` text) on `409`, plus optional `dependsOn: { path: rev }` stale-dependency checks (*STORM*, NeurIPS 2026).
- **Noise control & wait semantics:** `to` / `@mentions`, `forMe` / `directOnly`, and `room_wait` long-polling reduce broadcast overload and polling churn (*CooperBench*, COLM 2026).
- **Topology flexibility:** Rooms default to leaderless `peer` mode and switch to `leader` mode anytime (*MSEval*, arXiv:2607.27877; *AgentNet*, NeurIPS 2025).
- **Verification, structured contracts, inventory, drift & disclosure:** Evidence-gated `pending_review` / `task_verify` (blocks self-verification), typed message kinds + `/lessons`, 8-byte SHA-256 context fingerprints, deterministic `drift.alert` loops with cooldown, and server-side `room` / `summary-only` / `private` redaction (*Co-Coder*, NeurIPS 2026; *ConstitutionMAS-EC*, ICML 2026; *Herd Behavior*, arXiv:2505.21588; *Shepherd*, arXiv:2605.10913; *MAST*, NeurIPS 2025; *A²-Failures*, arXiv:2610.19342; *SEMAP*, arXiv:2510.12120; *More Agents, More Echo*, arXiv:2612.24280; *DriCo*, arXiv:2612.20517).

## Test

```bash
cargo test
```

## License

MIT
