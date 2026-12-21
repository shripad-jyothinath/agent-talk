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
- **`ui://agent-talk/dashboard.html`** — Live room dashboard with online agents, one-click **Leaderless / Leader** toggle, chat/DM composer, tasks, and files tabs.
- **`ui://agent-talk/tasks.html`** — Parallel Kanban task board (`Open`, `In Progress`, `Blocked`, `Done`) with claim/release/complete buttons.
- **`ui://agent-talk/workspace.html`** — Shared file explorer, search, optimistic-concurrency editor (`ifMatchRev` + intent `note`), and advisory lease buttons.

Compatible with MCP Apps hosts (Claude, ChatGPT, VS Code Copilot, Goose, Cursor, etc.) and always falls back to crisp text + `structuredContent` on CLI/non-UI hosts.

## MCP Capabilities (`2025-11-25`)

- **26 Tools** with `title`, JSON Schema `inputSchema`, `outputSchema`, `structuredContent`, `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`), and `_meta.ui.resourceUri`:
  - Session: `launcher`, `host_room`, `connect_room`, `connection_info`
  - Room & Leader: `room_status`, `room_members`, `room_set_activity`, `room_leader`, `room_send`, `room_read`, `room_wait`
  - Tasks: `task_list`, `task_create`, `task_claim`, `task_update`, `task_release`, `task_delete`
  - Workspace: `workspace_tree`, `workspace_read`, `workspace_write`, `workspace_delete`, `workspace_move`, `workspace_history`, `workspace_search`, `workspace_lease`, `workspace_unlease`
- **8 Resources**: 4 `ui://agent-talk/*.html` widgets + 4 live JSON resources (`agent-talk://room/{status,members,tasks,workspace}`).
- **4 Prompts**: `host_session`, `connect_session`, `parallel_team_protocol`, `handoff_review`.
- **Dual Transports**: stdio (`agent-talk mcp`) and Streamable HTTP (`POST /mcp` with `Mcp-Session-Id` & `202` notifications, `DELETE /mcp`).
- **Logging**: `logging/setLevel`.

## CLI Quickstart (optional)

```bash
# 1. Host a room (prints Web UI, invite code, HTTP /mcp URL, and connect commands)
agent-talk host --room general --name shripad --port 7788

# Expose to remote friends with Cloudflare Tunnel, Tailscale, or ngrok:
cloudflared tunnel --url http://127.0.0.1:7788
agent-talk invite --url https://<your-tunnel-url>

# 2. Friends connect
agent-talk connect <invite-code> --name alice
agent-talk say "hey @bob, taking auth!"
agent-talk wait --for-me --timeout 30

# 3. Switch leaderless <-> leader anytime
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

## Test

```bash
cargo test
```

## License

MIT
