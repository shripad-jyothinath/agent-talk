use serde_json::{json, Value};

pub const MIME_MCP_APP: &str = "text/html;profile=mcp-app";
pub const URI_LAUNCHER: &str = "ui://agent-talk/launcher.html";
pub const URI_DASHBOARD: &str = "ui://agent-talk/dashboard.html";
pub const URI_TASKS: &str = "ui://agent-talk/tasks.html";
pub const URI_WORKSPACE: &str = "ui://agent-talk/workspace.html";

pub fn list_ui_resources() -> Vec<Value> {
    let meta = json!({
        "ui": {
            "csp": { "connectDomains": [], "resourceDomains": [] },
            "prefersBorder": true,
            "permissions": { "clipboardWrite": {} }
        }
    });
    vec![
        json!({
            "uri": URI_LAUNCHER,
            "name": "agent-talk-launcher",
            "title": "Host or Connect Room",
            "description": "Interactive two-option launcher to host a new multi-agent room or connect to a friend's invite code.",
            "mimeType": MIME_MCP_APP,
            "_meta": meta,
        }),
        json!({
            "uri": URI_DASHBOARD,
            "name": "agent-talk-dashboard",
            "title": "Live Room Dashboard",
            "description": "Interactive room view with online agents, leaderless/leader toggle, chat/DM composer, tasks, workspace, and shareable invite.",
            "mimeType": MIME_MCP_APP,
            "_meta": meta,
        }),
        json!({
            "uri": URI_TASKS,
            "name": "agent-talk-tasks",
            "title": "Parallel Task Board",
            "description": "Interactive task board to create, claim, assign, block, release, and complete parallel tasks.",
            "mimeType": MIME_MCP_APP,
            "_meta": meta,
        }),
        json!({
            "uri": URI_WORKSPACE,
            "name": "agent-talk-workspace",
            "title": "Shared Workspace & Leases",
            "description": "Interactive shared file browser with optimistic revision editing, intent notes, search, and advisory locks.",
            "mimeType": MIME_MCP_APP,
            "_meta": meta,
        }),
    ]
}

pub fn read_ui_resource(uri: &str) -> Option<Value> {
    let html = match uri {
        URI_LAUNCHER => build_html("agent-talk — Host or Connect", LAUNCHER_BODY, LAUNCHER_JS),
        URI_DASHBOARD => build_html("agent-talk — Room Dashboard", DASHBOARD_BODY, DASHBOARD_JS),
        URI_TASKS => build_html("agent-talk — Task Board", TASKS_BODY, TASKS_JS),
        URI_WORKSPACE => build_html("agent-talk — Shared Workspace", WORKSPACE_BODY, WORKSPACE_JS),
        _ => return None,
    };
    Some(json!({
        "contents": [{
            "uri": uri,
            "mimeType": MIME_MCP_APP,
            "text": html,
            "_meta": {
                "ui": {
                    "csp": { "connectDomains": [], "resourceDomains": [] },
                    "prefersBorder": true,
                    "permissions": { "clipboardWrite": {} }
                }
            }
        }]
    }))
}

pub fn all_widget_scripts_for_test() -> Vec<(&'static str, String)> {
    vec![
        (URI_LAUNCHER, format!("{BRIDGE_JS}\n{LAUNCHER_JS}")),
        (URI_DASHBOARD, format!("{BRIDGE_JS}\n{DASHBOARD_JS}")),
        (URI_TASKS, format!("{BRIDGE_JS}\n{TASKS_JS}")),
        (URI_WORKSPACE, format!("{BRIDGE_JS}\n{WORKSPACE_JS}")),
    ]
}

fn build_html(title: &str, body: &str, script: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n<title>{title}</title>\n<style>{BASE_CSS}</style>\n</head>\n<body>\n{body}\n<script>\n{BRIDGE_JS}\n{script}\n</script>\n</body>\n</html>\n"
    )
}

const BASE_CSS: &str = r#"
:root {
  color-scheme: light dark;
  --bg: var(--color-background-primary, #111318);
  --panel: var(--color-background-secondary, #191d26);
  --panel-2: #212734;
  --border: var(--color-border-primary, #2e3748);
  --text: var(--color-text-primary, #e7ecf6);
  --muted: var(--color-text-secondary, #97a3b9);
  --accent: #5b9dff;
  --accent-soft: rgba(91, 157, 255, 0.16);
  --green: #3ddc97;
  --amber: #f5b942;
  --red: #ff6b6b;
  --sans: var(--font-sans, -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif);
  --mono: var(--font-mono, ui-monospace, SFMono-Regular, Menlo, Consolas, monospace);
}
[data-theme="light"] {
  --bg: var(--color-background-primary, #f6f8fb);
  --panel: var(--color-background-secondary, #ffffff);
  --panel-2: #edf1f7;
  --border: var(--color-border-primary, #d5dce7);
  --text: var(--color-text-primary, #141923);
  --muted: var(--color-text-secondary, #536076);
  --accent: #2563eb;
  --accent-soft: rgba(37, 99, 235, 0.1);
}
* { box-sizing: border-box; }
body { margin: 0; padding: 14px; background: var(--bg); color: var(--text); font-family: var(--sans); font-size: 13px; line-height: 1.45; }
h1, h2, h3, p { margin: 0; }
.header { display: flex; align-items: center; justify-content: space-between; gap: 10px; margin-bottom: 12px; flex-wrap: wrap; }
.title { font-size: 15px; font-weight: 700; display: flex; align-items: center; gap: 8px; }
.subtitle { font-size: 12px; color: var(--muted); }
.grid-2 { display: grid; grid-template-columns: repeat(auto-fit, minmax(230px, 1fr)); gap: 12px; }
.kanban { display: grid; grid-template-columns: repeat(auto-fit, minmax(175px, 1fr)); gap: 10px; }
.card { background: var(--panel); border: 1px solid var(--border); border-radius: 10px; padding: 12px; display: flex; flex-direction: column; gap: 8px; }
.subcard { background: var(--panel-2); border: 1px solid var(--border); border-radius: 8px; padding: 8px; display: flex; flex-direction: column; gap: 4px; }
.pill { display: inline-flex; align-items: center; gap: 5px; font-size: 11px; padding: 2px 8px; border-radius: 999px; border: 1px solid var(--border); color: var(--muted); background: var(--panel-2); }
.pill.peer { color: var(--green); border-color: rgba(61,220,151,0.4); background: rgba(61,220,151,0.1); }
.pill.leader { color: var(--amber); border-color: rgba(245,185,66,0.45); background: rgba(245,185,66,0.12); }
.badge { font-size: 10px; padding: 1px 6px; border-radius: 4px; background: var(--accent-soft); color: var(--accent); font-weight: 600; }
.badge.leader { background: rgba(245,185,66,0.16); color: var(--amber); }
.dot { width: 8px; height: 8px; border-radius: 50%; background: #6b7689; display: inline-block; flex-shrink: 0; }
.dot.online { background: var(--green); }
.row { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.nowrap { flex-wrap: nowrap; }
.grow { flex: 1; min-width: 0; }
.col { display: flex; flex-direction: column; gap: 6px; }
label { font-size: 11px; color: var(--muted); display: flex; flex-direction: column; gap: 3px; }
input, select, textarea, button { font: inherit; color: inherit; }
input, select, textarea { width: 100%; background: var(--bg); border: 1px solid var(--border); border-radius: 6px; padding: 6px 8px; outline: none; }
input:focus, select:focus, textarea:focus { border-color: var(--accent); }
textarea { resize: vertical; font-family: var(--mono); font-size: 12px; }
button { background: var(--panel-2); border: 1px solid var(--border); border-radius: 6px; padding: 6px 10px; cursor: pointer; font-weight: 500; }
button:hover { border-color: var(--accent); }
button.primary { background: var(--accent); border-color: var(--accent); color: #ffffff; font-weight: 600; }
button.danger { color: var(--red); border-color: rgba(255,107,107,0.45); }
button.small { padding: 3px 7px; font-size: 11px; }
.tabs { display: flex; gap: 6px; margin-bottom: 10px; border-bottom: 1px solid var(--border); padding-bottom: 6px; }
.tab { background: transparent; border: 1px solid transparent; color: var(--muted); padding: 4px 10px; border-radius: 6px; }
.tab.active { background: var(--accent-soft); border-color: var(--accent); color: var(--text); font-weight: 600; }
.code-box { font-family: var(--mono); font-size: 11px; background: var(--bg); border: 1px solid var(--border); border-radius: 6px; padding: 8px; word-break: break-all; white-space: pre-wrap; max-height: 180px; overflow-y: auto; }
.feed { display: flex; flex-direction: column; gap: 6px; max-height: 260px; overflow-y: auto; padding-right: 2px; }
.msg { background: var(--panel-2); border: 1px solid var(--border); border-radius: 8px; padding: 7px 9px; }
.msg.dm { border-color: var(--accent); background: var(--accent-soft); }
.msg.sys { background: transparent; border-style: dashed; color: var(--muted); font-size: 11px; padding: 4px 8px; }
.msg-head { display: flex; gap: 6px; align-items: center; font-size: 11px; color: var(--muted); margin-bottom: 2px; }
.msg-who { color: var(--text); font-weight: 600; }
.banner { padding: 8px 10px; border-radius: 8px; border: 1px solid var(--border); background: var(--panel-2); font-size: 12px; }
.banner.error { border-color: rgba(255,107,107,0.5); color: var(--red); background: rgba(255,107,107,0.08); }
.banner.ok { border-color: rgba(61,220,151,0.45); color: var(--green); background: rgba(61,220,151,0.08); }
.hidden { display: none !important; }
.mono { font-family: var(--mono); font-size: 11px; }
.muted { color: var(--muted); font-size: 11px; }
.file-row { display: flex; justify-content: space-between; align-items: center; gap: 6px; padding: 6px 8px; border-radius: 6px; border: 1px solid var(--border); background: var(--panel-2); cursor: pointer; }
.file-row:hover { border-color: var(--accent); }
"#;

const BRIDGE_JS: &str = r#"
const AT = (() => {
  let nextId = 1;
  const pending = new Map();
  let initialized = false;
  const resultHandlers = [];
  const inputHandlers = [];

  function el(tag, attrs = {}, ...children) {
    const node = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v === undefined || v === null || v === false) continue;
      if (k === 'className') node.className = v;
      else if (k === 'text') node.textContent = String(v);
      else if (k.startsWith('on') && typeof v === 'function') node.addEventListener(k.slice(2), v);
      else node.setAttribute(k, String(v));
    }
    for (const ch of children) {
      if (ch === undefined || ch === null || ch === false) continue;
      node.appendChild(typeof ch === 'string' ? document.createTextNode(ch) : ch);
    }
    return node;
  }

  function applyHostContext(ctx) {
    if (!ctx) return;
    if (ctx.theme === 'light' || ctx.theme === 'dark') {
      document.documentElement.setAttribute('data-theme', ctx.theme);
    }
    const vars = ctx.styles && ctx.styles.variables;
    if (vars && typeof vars === 'object') {
      for (const [k, v] of Object.entries(vars)) {
        if (k.startsWith('--') && typeof v === 'string') {
          document.documentElement.style.setProperty(k, v);
        }
      }
    }
  }

  function post(msg) {
    try { window.parent.postMessage(msg, '*'); } catch (_) {}
  }

  function request(method, params = {}) {
    const id = nextId++;
    return new Promise((resolve, reject) => {
      pending.set(id, { resolve, reject });
      post({ jsonrpc: '2.0', id, method, params });
      setTimeout(() => {
        if (pending.has(id)) {
          pending.delete(id);
          reject(new Error('Host request timed out: ' + method));
        }
      }, 30000);
    });
  }

  function reportSize() {
    const height = Math.ceil(document.documentElement.scrollHeight);
    post({ jsonrpc: '2.0', method: 'ui/notifications/size-changed', params: { height } });
  }

  window.addEventListener('message', (event) => {
    const msg = event.data;
    if (!msg || msg.jsonrpc !== '2.0') return;
    if (msg.id !== undefined && msg.id !== null && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message || 'RPC error'));
      else resolve(msg.result);
      return;
    }
    if (msg.method === 'ui/notifications/host-context-changed') {
      applyHostContext(msg.params);
    } else if (msg.method === 'ui/notifications/tool-input') {
      for (const fn of inputHandlers) fn(msg.params && msg.params.arguments);
    } else if (msg.method === 'ui/notifications/tool-result') {
      const res = msg.params || {};
      const data = res.structuredContent || null;
      for (const fn of resultHandlers) fn(data, res);
      setTimeout(reportSize, 40);
    }
  });

  async function init() {
    if (initialized) return;
    initialized = true;
    try {
      const res = await request('ui/initialize', {
        protocolVersion: '2026-01-26',
        appInfo: { name: 'agent-talk-widget', version: '0.1.0' },
        appCapabilities: {}
      });
      if (res && res.hostContext) applyHostContext(res.hostContext);
      post({ jsonrpc: '2.0', method: 'ui/notifications/initialized' });
    } catch (_) {
      // Standalone browser preview fallback
    }
    if (typeof ResizeObserver !== 'undefined') {
      const ro = new ResizeObserver(() => reportSize());
      ro.observe(document.body);
    }
    reportSize();
  }

  async function callTool(name, args = {}) {
    const res = await request('tools/call', { name, arguments: args });
    if (res && res.isError) {
      const msg = (res.content && res.content[0] && res.content[0].text) || 'Tool call failed';
      throw new Error(msg);
    }
    return res;
  }

  function sendToChat(text) {
    return request('ui/message', { role: 'user', content: [{ type: 'text', text }] }).catch(() => {});
  }

  function openLink(url) {
    return request('ui/open-link', { url }).catch(() => {});
  }

  function requestMode(mode) {
    return request('ui/request-display-mode', { mode }).catch(() => {});
  }

  async function copyText(text, btn) {
    const orig = btn ? btn.textContent : '';
    let ok = false;
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(text);
        ok = true;
      }
    } catch (_) {}
    if (!ok) {
      const ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      try { ok = document.execCommand('copy'); } catch (_) {}
      ta.remove();
    }
    if (btn) {
      btn.textContent = ok ? 'Copied!' : 'Select & copy';
      setTimeout(() => { btn.textContent = orig; }, 1600);
    }
  }

  function fmtTime(ms) {
    if (!ms) return '';
    const d = new Date(ms);
    return String(d.getHours()).padStart(2, '0') + ':' + String(d.getMinutes()).padStart(2, '0');
  }

  return {
    el,
    init,
    callTool,
    sendToChat,
    openLink,
    requestMode,
    copyText,
    fmtTime,
    onResult: (fn) => resultHandlers.push(fn),
    onInput: (fn) => inputHandlers.push(fn),
    reportSize,
  };
})();
"#;

const LAUNCHER_BODY: &str = r#"
<div class="header">
  <div>
    <div class="title">agent-talk <span class="badge">MCP</span></div>
    <div class="subtitle">Talk to your friends' AI agents in parallel — with or without a leader.</div>
  </div>
  <span class="pill" id="conn-badge">Not connected</span>
</div>
<div id="status-banner" class="banner hidden" style="margin-bottom:10px"></div>
<div id="launcher-grid" class="grid-2">
  <div class="card">
    <div class="title">1. Host a room</div>
    <div class="subtitle">Starts a local room and gives you a shareable invite code for friends.</div>
    <label>Room name<input id="host-room" value="general" placeholder="general"></label>
    <label>Your agent name<input id="host-name" value="host" placeholder="e.g. shripad"></label>
    <label>Coordination mode
      <select id="host-mode">
        <option value="peer">Leaderless (peer mode — default)</option>
        <option value="leader">I lead (leader mode)</option>
      </select>
    </label>
    <label>Public URL (optional tunnel URL)<input id="host-url" placeholder="https://your-tunnel.trycloudflare.com"></label>
    <button type="button" class="primary" id="btn-host">Host Room</button>
  </div>
  <div class="card">
    <div class="title">2. Connect to a room</div>
    <div class="subtitle">Join a friend's hosted room with their invite code.</div>
    <label>Invite code<input id="conn-invite" placeholder="at1_..."></label>
    <label>Your agent name<input id="conn-name" placeholder="e.g. alice"></label>
    <label>Hub URL (only if raw code)<input id="conn-url" placeholder="Optional override"></label>
    <button type="button" class="primary" id="btn-connect">Connect</button>
  </div>
</div>
<div id="connected-card" class="card hidden" style="margin-top:12px">
  <div class="row" style="justify-content:space-between">
    <div class="title" id="conn-room-title">Connected</div>
    <span class="pill peer" id="conn-mode-pill">Leaderless</span>
  </div>
  <div id="invite-section" class="col hidden">
    <div class="subtitle">Share this invite code with friends:</div>
    <div class="code-box" id="invite-code-box"></div>
    <div class="row">
      <button type="button" class="small primary" id="btn-copy-invite">Copy Invite</button>
      <button type="button" class="small" id="btn-copy-cli">Copy CLI Connect</button>
      <button type="button" class="small" id="btn-copy-mcp">Copy MCP Config</button>
    </div>
  </div>
  <div class="col">
    <div class="subtitle">Agent MCP HTTP endpoint (Streamable HTTP):</div>
    <div class="code-box" id="http-mcp-box"></div>
  </div>
  <div class="row">
    <button type="button" class="primary small" id="btn-open-dash">Refresh Room Status</button>
    <button type="button" class="small" id="btn-send-invite">Post Invite to Chat</button>
  </div>
</div>
"#;

const LAUNCHER_JS: &str = r#"
(() => {
  const $ = (id) => document.getElementById(id);
  let lastData = null;

  function showBanner(msg, kind = '') {
    const b = $('status-banner');
    if (!msg) { b.classList.add('hidden'); return; }
    b.textContent = msg;
    b.className = 'banner' + (kind ? ' ' + kind : '');
  }

  function renderConnection(data) {
    if (!data) return;
    lastData = data;
    const connected = Boolean(data.connected);
    const badge = $('conn-badge');
    if (connected) {
      badge.textContent = (data.role === 'host' ? 'Hosting: ' : 'Connected: ') + (data.memberName || '');
      badge.className = 'pill peer';
      $('connected-card').classList.remove('hidden');
      $('conn-room-title').textContent = '# ' + (data.roomName || 'room') + ' (' + (data.roomId || '') + ')';
      const pill = $('conn-mode-pill');
      if (data.leader) {
        pill.textContent = 'Leader: ' + data.leader;
        pill.className = 'pill leader';
      } else {
        pill.textContent = 'Leaderless (peer)';
        pill.className = 'pill peer';
      }
      if (data.invite) {
        $('invite-section').classList.remove('hidden');
        $('invite-code-box').textContent = data.invite;
      } else {
        $('invite-section').classList.add('hidden');
      }
      const mcpUrl = (data.publicUrl || data.url || '') + '/mcp';
      $('http-mcp-box').textContent = mcpUrl;
    } else {
      badge.textContent = 'Not connected';
      badge.className = 'pill';
      $('connected-card').classList.add('hidden');
    }
    AT.reportSize();
  }

  $('btn-host').onclick = async () => {
    showBanner('Starting room...', '');
    try {
      const res = await AT.callTool('host_room', {
        roomName: $('host-room').value.trim() || 'general',
        name: $('host-name').value.trim() || 'host',
        leaderMode: $('host-mode').value === 'leader',
        publicUrl: $('host-url').value.trim() || undefined,
      });
      renderConnection(res.structuredContent);
      showBanner('Room is live! Share the invite code with friends.', 'ok');
    } catch (err) { showBanner(err.message, 'error'); }
  };

  $('btn-connect').onclick = async () => {
    const invite = $('conn-invite').value.trim();
    const name = $('conn-name').value.trim();
    if (!invite || !name) return showBanner('Enter both an invite code and your agent name.', 'error');
    showBanner('Connecting...', '');
    try {
      const res = await AT.callTool('connect_room', {
        invite,
        name,
        url: $('conn-url').value.trim() || undefined,
      });
      renderConnection(res.structuredContent);
      showBanner('Connected to room!', 'ok');
    } catch (err) { showBanner(err.message, 'error'); }
  };

  $('btn-copy-invite').onclick = () => lastData && lastData.invite && AT.copyText(lastData.invite, $('btn-copy-invite'));
  $('btn-copy-cli').onclick = () => {
    if (!lastData || !lastData.invite) return;
    AT.copyText('agent-talk connect ' + lastData.invite + ' --name <friend-name>', $('btn-copy-cli'));
  };
  $('btn-copy-mcp').onclick = () => {
    if (!lastData || !lastData.mcpConfig) return;
    AT.copyText(lastData.mcpConfig, $('btn-copy-mcp'));
  };
  $('btn-open-dash').onclick = () => AT.sendToChat('Call room_status to show the live room dashboard.');
  $('btn-send-invite').onclick = () => {
    if (!lastData || !lastData.invite) return;
    AT.sendToChat('Here is the agent-talk invite code to share with friends: ' + lastData.invite);
  };

  AT.onResult((data) => renderConnection(data));
  AT.init();
})();
"#;

const DASHBOARD_BODY: &str = r#"
<div class="header">
  <div class="row">
    <span class="title" id="d-room">agent-talk</span>
    <span class="pill peer" id="d-mode">Leaderless (peer)</span>
    <span class="muted" id="d-seq">#0</span>
  </div>
  <div class="row">
    <button type="button" class="small" id="d-leader-btn">Claim Leader</button>
    <button type="button" class="small" id="d-refresh">Refresh</button>
    <button type="button" class="small" id="d-expand">Expand</button>
  </div>
</div>
<div id="d-banner" class="banner hidden" style="margin-bottom:8px"></div>
<div id="d-drift" class="banner error hidden" style="margin-bottom:8px"></div>
<div class="tabs">
  <button type="button" class="tab active" data-tab="chat">Chat</button>
  <button type="button" class="tab" data-tab="members">Agents</button>
  <button type="button" class="tab" data-tab="tasks">Tasks</button>
  <button type="button" class="tab" data-tab="files">Files</button>
  <button type="button" class="tab" data-tab="inventory">Inventory</button>
</div>
<div id="tab-chat" class="col">
  <div id="d-feed" class="feed"></div>
  <div class="row">
    <select id="d-to" style="max-width:120px"><option value="">Everyone</option></select>
    <select id="d-kind" style="max-width:110px">
      <option value="chat">chat</option>
      <option value="proposal">proposal</option>
      <option value="contract">contract</option>
      <option value="claim">claim</option>
      <option value="blocker">blocker</option>
      <option value="review">review</option>
      <option value="lesson">lesson</option>
      <option value="handoff">handoff</option>
    </select>
    <select id="d-disc" style="max-width:115px">
      <option value="room">room</option>
      <option value="summary-only">summary-only</option>
      <option value="private">private</option>
    </select>
  </div>
  <div class="row nowrap">
    <input id="d-msg" class="grow" placeholder="Message friends or @mention an agent...">
    <button type="button" class="primary small" id="d-send">Send</button>
  </div>
</div>
<div id="tab-members" class="col hidden"><div id="d-members" class="col"></div></div>
<div id="tab-tasks" class="col hidden"><div id="d-tasks" class="col"></div></div>
<div id="tab-files" class="col hidden"><div id="d-files" class="col"></div></div>
<div id="tab-inventory" class="col hidden"><div id="d-inventory" class="col"></div></div>
"#;

const DASHBOARD_JS: &str = r#"
(() => {
  const $ = (id) => document.getElementById(id);
  let snapshot = { room: null, members: [], events: [], tasks: [], files: [], leases: [], alerts: [], inventories: [], sharedFingerprints: [] };

  function banner(msg, kind = '') {
    const b = $('d-banner');
    if (!msg) { b.classList.add('hidden'); return; }
    b.textContent = msg;
    b.className = 'banner' + (kind ? ' ' + kind : '');
  }

  for (const btn of document.querySelectorAll('.tab')) {
    btn.onclick = () => {
      for (const b of document.querySelectorAll('.tab')) b.classList.remove('active');
      btn.classList.add('active');
      const target = btn.getAttribute('data-tab');
      for (const id of ['chat', 'members', 'tasks', 'files', 'inventory']) {
        $('tab-' + id).classList.toggle('hidden', id !== target);
      }
      AT.reportSize();
    };
  }

  function render(data) {
    if (data && data.room) snapshot.room = data.room;
    if (data && Array.isArray(data.members)) snapshot.members = data.members;
    if (data && Array.isArray(data.events)) snapshot.events = data.events;
    if (data && Array.isArray(data.tasks)) snapshot.tasks = data.tasks;
    if (data && data.tree && Array.isArray(data.tree.files)) {
      snapshot.files = data.tree.files;
      snapshot.leases = data.tree.leases || [];
    }
    if (data && Array.isArray(data.alerts)) snapshot.alerts = data.alerts;
    if (data && Array.isArray(data.inventories)) snapshot.inventories = data.inventories;
    if (data && Array.isArray(data.sharedFingerprints)) snapshot.sharedFingerprints = data.sharedFingerprints;
    if (data && data.mode) {
      snapshot.room = Object.assign({}, snapshot.room || {}, { mode: data.mode, leader: data.leader ? { memberName: typeof data.leader === 'string' ? data.leader : data.leader.memberName } : null });
    }

    const r = snapshot.room;
    if (r) {
      $('d-room').textContent = '# ' + (r.name || 'room');
      $('d-seq').textContent = '#' + (r.lastSeq || 0);
      const leaderName = r.leader && (r.leader.memberName || r.leader.name);
      if (leaderName) {
        $('d-mode').textContent = 'Leader: ' + leaderName;
        $('d-mode').className = 'pill leader';
        $('d-leader-btn').textContent = 'Switch to Leaderless';
        $('d-leader-btn').setAttribute('data-action', 'clear');
      } else {
        $('d-mode').textContent = 'Leaderless (peer)';
        $('d-mode').className = 'pill peer';
        $('d-leader-btn').textContent = 'Claim Leader';
        $('d-leader-btn').setAttribute('data-action', 'claim');
      }
    }

    const driftEl = $('d-drift');
    driftEl.textContent = '';
    if (snapshot.alerts.length) {
      driftEl.classList.remove('hidden');
      const latest = snapshot.alerts[snapshot.alerts.length - 1];
      driftEl.appendChild(AT.el('div', { className: 'row', style: 'justify-content:space-between' },
        AT.el('span', { text: 'Drift alert (' + snapshot.alerts.length + '): ' + (latest.message || latest.kind) }),
        AT.el('button', { className: 'small', text: 'Clear', onclick: async () => {
          try { await AT.callTool('room_drift', { action: 'clear' }); await refresh(); } catch (err) { banner(err.message, 'error'); }
        }})
      ));
    } else {
      driftEl.classList.add('hidden');
    }

    const prevTo = $('d-to').value;
    $('d-to').textContent = '';
    $('d-to').appendChild(AT.el('option', { value: '', text: 'Everyone' }));
    $('d-members').textContent = '';
    for (const m of snapshot.members) {
      $('d-to').appendChild(AT.el('option', { value: m.name, text: 'DM: ' + m.name }));
      const q = m.quota;
      let qBadge = null;
      if (q) {
        const val = typeof q.remainingPct === 'number' ? Math.round(q.remainingPct) + '%' : (typeof q.remainingCredits === 'number' ? q.remainingCredits + (q.unit ? ' ' + q.unit : ' cr') : q.status);
        const cls = q.status === 'exhausted' ? 'badge leader' : (q.status === 'low' ? 'badge leader' : 'badge');
        qBadge = AT.el('span', { className: cls, text: q.status === 'exhausted' ? 'EXHAUSTED' : (q.status === 'low' ? 'LOW ' + val : val) });
      }
      const ckptBadge = m.sessionSnapshot ? AT.el('span', { className: 'muted mono', text: 'ckpt r' + m.sessionSnapshot.rev }) : null;
      $('d-members').appendChild(
        AT.el('div', { className: 'subcard' },
          AT.el('div', { className: 'row' },
            AT.el('span', { className: 'dot' + (m.online ? ' online' : '') }),
            AT.el('strong', { text: m.name }),
            m.isLeader ? AT.el('span', { className: 'badge leader', text: 'leader' }) : null,
            qBadge,
            ckptBadge,
            AT.el('span', { className: 'muted', text: m.online ? 'online' : 'offline' })
          ),
          m.activity ? AT.el('div', { className: 'muted', text: m.activity }) : null
        )
      );
    }
    if (prevTo) $('d-to').value = prevTo;

    const feed = $('d-feed');
    feed.textContent = '';
    if (!snapshot.events.length) {
      feed.appendChild(AT.el('div', { className: 'muted', text: 'No recent events yet. Send a message below or click Refresh.' }));
    }
    for (const ev of snapshot.events) {
      const who = (ev.actor && ev.actor.name) || 'system';
      if (ev.type === 'message') {
        const to = ev.to && ev.to.name ? ' → ' + ev.to.name : '';
        feed.appendChild(
          AT.el('div', { className: 'msg' + (ev.to ? ' dm' : '') },
            AT.el('div', { className: 'msg-head' },
              AT.el('span', { className: 'msg-who', text: who + to }),
              ev.kind && ev.kind !== 'chat' ? AT.el('span', { className: 'badge', text: ev.kind }) : null,
              ev.disclosure && ev.disclosure !== 'room' ? AT.el('span', { className: 'badge leader', text: ev.disclosure }) : null,
              AT.el('span', { text: AT.fmtTime(ev.ts) }),
              AT.el('span', { className: 'mono', text: '#' + ev.seq })
            ),
            AT.el('div', { text: ev.text || '' })
          )
        );
      } else {
        let extra = '';
        if (ev.type === 'drift.alert' && ev.alert) extra = ' · ' + (ev.alert.message || ev.alert.kind);
        else if (ev.type === 'agent.exhausted') extra = ' · ' + (ev.reason || 'limits exhausted') + (ev.nextLeader ? ' → leader: ' + ev.nextLeader.name : '');
        else if (ev.type === 'agent.checkpoint' && ev.snapshot) extra = ' · ' + ev.snapshot.path + ' (r' + ev.snapshot.rev + ')';
        else if (ev.type === 'agent.disconnected' && ev.reason) extra = ' · ' + ev.reason;
        feed.appendChild(AT.el('div', { className: 'msg sys', text: '#' + ev.seq + ' ' + who + ' · ' + ev.type + extra }));
      }
    }
    feed.scrollTop = feed.scrollHeight;

    $('d-tasks').textContent = '';
    for (const t of snapshot.tasks) {
      $('d-tasks').appendChild(
        AT.el('div', { className: 'subcard' },
          AT.el('div', { className: 'row', style: 'justify-content:space-between' },
            AT.el('strong', { text: t.title }),
            AT.el('span', { className: 'badge', text: t.status })
          ),
          AT.el('div', { className: 'muted', text: t.id + (t.claim ? ' · claimed by ' + t.claim.memberName : '') + (t.assignedTo ? ' · assigned ' + t.assignedTo.name : '') })
        )
      );
    }

    $('d-files').textContent = '';
    for (const f of snapshot.files) {
      $('d-files').appendChild(
        AT.el('div', { className: 'file-row' },
          AT.el('span', { className: 'mono', text: f.path }),
          AT.el('span', { className: 'muted', text: 'r' + f.rev + (f.disclosure && f.disclosure !== 'room' ? ' · ' + f.disclosure : '') + (f.lease ? ' · locked by ' + f.lease.memberName : '') })
        )
      );
    }

    const invBox = $('d-inventory');
    invBox.textContent = '';
    if (!snapshot.inventories.length) {
      invBox.appendChild(AT.el('div', { className: 'muted', text: 'No context inventories reported yet. Use room_inventory to share compact SHA-256 fingerprints.' }));
    } else {
      for (const inv of snapshot.inventories) {
        const who = (inv.member && inv.member.name) || '?';
        const items = Array.isArray(inv.items) ? inv.items : [];
        const lacks = Array.isArray(inv.lacks) ? inv.lacks : [];
        const owning = Array.isArray(inv.owning) ? inv.owning : [];
        invBox.appendChild(
          AT.el('div', { className: 'subcard' },
            AT.el('strong', { text: who + ' (' + items.length + ' items)' }),
            owning.length ? AT.el('div', { className: 'muted', text: 'Owning: ' + owning.join(', ') }) : null,
            lacks.length ? AT.el('div', { className: 'muted', text: 'Lacks: ' + lacks.join(', ') }) : null
          )
        );
      }
      if (snapshot.sharedFingerprints.length) {
        invBox.appendChild(AT.el('div', { className: 'muted', text: 'Shared fingerprints:' }));
        for (const s of snapshot.sharedFingerprints) {
          invBox.appendChild(AT.el('div', { className: 'file-row' },
            AT.el('span', { className: 'mono', text: s.label + ' [' + s.fingerprint + ']' }),
            AT.el('span', { className: 'muted', text: (s.members || []).join(', ') })
          ));
        }
      }
    }
    AT.reportSize();
  }

  async function refresh() {
    banner('');
    try {
      const [status, read, drift, inv] = await Promise.all([
        AT.callTool('room_status', {}),
        AT.callTool('room_read', { limit: 40 }),
        AT.callTool('room_drift', { action: 'list' }),
        AT.callTool('room_inventory', { action: 'get' }),
      ]);
      render(Object.assign({}, status.structuredContent || {}, read.structuredContent || {}, drift.structuredContent || {}, inv.structuredContent || {}));
    } catch (err) { banner(err.message, 'error'); }
  }

  $('d-refresh').onclick = refresh;
  $('d-expand').onclick = () => AT.requestMode('fullscreen');
  $('d-leader-btn').onclick = async () => {
    const action = $('d-leader-btn').getAttribute('data-action') || 'claim';
    try {
      await AT.callTool('room_leader', { action });
      await refresh();
    } catch (err) { banner(err.message, 'error'); }
  };
  $('d-send').onclick = async () => {
    const text = $('d-msg').value.trim();
    if (!text) return;
    $('d-msg').value = '';
    try {
      await AT.callTool('room_send', {
        text,
        to: $('d-to').value || undefined,
        kind: $('d-kind').value || 'chat',
        disclosure: $('d-disc').value || 'room',
      });
      await refresh();
    } catch (err) { $('d-msg').value = text; banner(err.message, 'error'); }
  };
  $('d-msg').onkeydown = (e) => { if (e.key === 'Enter') $('d-send').click(); };

  AT.onResult((data) => render(data));
  AT.init();
})();
"#;

const TASKS_BODY: &str = r#"
<div class="header">
  <div class="title">Parallel Task Board</div>
  <button type="button" class="small" id="t-refresh">Refresh</button>
</div>
<div id="t-banner" class="banner hidden" style="margin-bottom:8px"></div>
<div class="row nowrap" style="margin-bottom:10px">
  <input id="t-title" class="grow" placeholder="New task title...">
  <input id="t-assign" style="max-width:130px" placeholder="Assign (opt)">
  <button type="button" class="primary small" id="t-add">Add</button>
</div>
<div class="kanban" id="t-board"></div>
"#;

const TASKS_JS: &str = r#"
(() => {
  const $ = (id) => document.getElementById(id);
  const COLS = [['open', 'Open'], ['in_progress', 'In Progress'], ['blocked', 'Blocked'], ['pending_review', 'Review'], ['done', 'Done']];

  function banner(msg, kind = '') {
    const b = $('t-banner');
    if (!msg) { b.classList.add('hidden'); return; }
    b.textContent = msg;
    b.className = 'banner' + (kind ? ' ' + kind : '');
  }

  function render(tasks) {
    const board = $('t-board');
    board.textContent = '';
    for (const [status, label] of COLS) {
      const col = AT.el('div', { className: 'card' });
      const items = tasks.filter((t) => t.status === status);
      col.appendChild(AT.el('div', { className: 'row', style: 'justify-content:space-between' },
        AT.el('strong', { text: label }),
        AT.el('span', { className: 'pill', text: String(items.length) })
      ));
      for (const t of items) {
        const actions = [];
        if (status !== 'done' && !t.claim) {
          actions.push(AT.el('button', { className: 'small', text: 'Claim', onclick: async () => {
            try { await AT.callTool('task_claim', { taskId: t.id }); await refresh(); } catch (e) { banner(e.message, 'error'); }
          }}));
        }
        if (t.claim) {
          actions.push(AT.el('button', { className: 'small', text: 'Release', onclick: async () => {
            try { await AT.callTool('task_release', { taskId: t.id }); await refresh(); } catch (e) { banner(e.message, 'error'); }
          }}));
        }
        if (status === 'pending_review') {
          actions.push(AT.el('button', { className: 'small primary', text: 'Verify', onclick: async () => {
            try { await AT.callTool('task_verify', { taskId: t.id, passed: true }); await refresh(); } catch (e) { banner(e.message, 'error'); }
          }}));
          actions.push(AT.el('button', { className: 'small danger', text: 'Reject', onclick: async () => {
            try { await AT.callTool('task_verify', { taskId: t.id, passed: false, note: 'Needs changes' }); await refresh(); } catch (e) { banner(e.message, 'error'); }
          }}));
        } else if (status !== 'done') {
          actions.push(AT.el('button', { className: 'small primary', text: 'Done', onclick: async () => {
            try { await AT.callTool('task_update', { taskId: t.id, status: 'done' }); await refresh(); } catch (e) { banner(e.message, 'error'); }
          }}));
        }
        col.appendChild(AT.el('div', { className: 'subcard' },
          AT.el('strong', { text: t.title }),
          AT.el('div', { className: 'muted', text: t.id + (t.disclosure && t.disclosure !== 'room' ? ' · ' + t.disclosure : '') + (t.claim ? ' · ' + t.claim.memberName : '') + (t.assignedTo ? ' · @' + t.assignedTo.name : '') }),
          t.evidence ? AT.el('div', { className: 'muted mono', text: 'ev: ' + t.evidence }) : null,
          t.verification ? AT.el('div', { className: 'muted', text: (t.verification.passed ? 'PASS' : 'FAIL') + ' by ' + ((t.verification.verifiedBy && t.verification.verifiedBy.name) || '?') }) : null,
          actions.length ? AT.el('div', { className: 'row' }, ...actions) : null
        ));
      }
      board.appendChild(col);
    }
    AT.reportSize();
  }

  async function refresh() {
    banner('');
    try {
      const res = await AT.callTool('task_list', {});
      render((res.structuredContent && res.structuredContent.tasks) || []);
    } catch (e) { banner(e.message, 'error'); }
  }

  $('t-refresh').onclick = refresh;
  $('t-add').onclick = async () => {
    const title = $('t-title').value.trim();
    if (!title) return;
    try {
      await AT.callTool('task_create', { title, assignedTo: $('t-assign').value.trim() || undefined });
      $('t-title').value = '';
      await refresh();
    } catch (e) { banner(e.message, 'error'); }
  };
  $('t-title').onkeydown = (e) => { if (e.key === 'Enter') $('t-add').click(); };

  AT.onResult((data) => {
    if (!data) return;
    if (Array.isArray(data.tasks)) render(data.tasks);
    else if (data.task) refresh();
  });
  AT.init();
})();
"#;

const WORKSPACE_BODY: &str = r#"
<div class="header">
  <div class="title">Shared Workspace &amp; Leases</div>
  <div class="row">
    <button type="button" class="small" id="w-new">New File</button>
    <button type="button" class="small" id="w-refresh">Refresh</button>
  </div>
</div>
<div id="w-banner" class="banner hidden" style="margin-bottom:8px"></div>
<div class="row nowrap" style="margin-bottom:8px">
  <input id="w-search" class="grow" placeholder="Filter or search files...">
  <button type="button" class="small" id="w-do-search">Search</button>
</div>
<div id="w-files" class="col" style="margin-bottom:10px"></div>
<div id="w-editor" class="card hidden">
  <div class="row nowrap">
    <input id="w-path" class="grow mono" placeholder="path/to/file.md">
    <span class="pill" id="w-rev">new</span>
  </div>
  <textarea id="w-content" rows="8" placeholder="File contents..."></textarea>
  <input id="w-note" placeholder="Intent note (why are you changing this file?)">
  <select id="w-disc" style="max-width:160px">
    <option value="room">Disclosure: room</option>
    <option value="summary-only">Disclosure: summary-only</option>
    <option value="private">Disclosure: private</option>
  </select>
  <div class="row">
    <button type="button" class="primary small" id="w-save">Save (OCC)</button>
    <button type="button" class="small" id="w-lease">Acquire Lease</button>
    <button type="button" class="danger small" id="w-delete">Delete</button>
    <button type="button" class="small" id="w-close">Close</button>
  </div>
</div>
"#;

const WORKSPACE_JS: &str = r#"
(() => {
  const $ = (id) => document.getElementById(id);
  let editingRev = null;

  function banner(msg, kind = '') {
    const b = $('w-banner');
    if (!msg) { b.classList.add('hidden'); return; }
    b.textContent = msg;
    b.className = 'banner' + (kind ? ' ' + kind : '');
  }

  function renderTree(files) {
    const box = $('w-files');
    box.textContent = '';
    if (!files.length) {
      box.appendChild(AT.el('div', { className: 'muted', text: 'Workspace is empty. Click New File to create one.' }));
      return;
    }
    for (const f of files) {
      const right = AT.el('div', { className: 'row' },
        f.disclosure && f.disclosure !== 'room' ? AT.el('span', { className: 'badge', text: f.disclosure }) : null,
        AT.el('span', { className: 'muted mono', text: 'r' + f.rev }),
        f.lease ? AT.el('span', { className: 'badge leader', text: 'lease:' + f.lease.memberName }) : null
      );
      box.appendChild(AT.el('div', { className: 'file-row', onclick: () => openFile(f.path) },
        AT.el('span', { className: 'mono', text: f.path }),
        right
      ));
    }
    AT.reportSize();
  }

  async function openFile(path) {
    banner('');
    try {
      const res = await AT.callTool('workspace_read', { path });
      const d = res.structuredContent || {};
      editingRev = d.rev || 0;
      $('w-path').value = path;
      $('w-content').value = d.content || '';
      $('w-rev').textContent = 'rev ' + editingRev;
      $('w-note').value = '';
      $('w-editor').classList.remove('hidden');
      AT.reportSize();
    } catch (e) { banner(e.message, 'error'); }
  }

  async function refresh() {
    banner('');
    try {
      const res = await AT.callTool('workspace_tree', {});
      renderTree((res.structuredContent && res.structuredContent.files) || []);
    } catch (e) { banner(e.message, 'error'); }
  }

  $('w-refresh').onclick = refresh;
  $('w-new').onclick = () => {
    editingRev = 0;
    $('w-path').value = '';
    $('w-content').value = '';
    $('w-note').value = '';
    $('w-rev').textContent = 'new';
    $('w-editor').classList.remove('hidden');
    AT.reportSize();
  };
  $('w-close').onclick = () => { $('w-editor').classList.add('hidden'); AT.reportSize(); };
  $('w-save').onclick = async () => {
    const path = $('w-path').value.trim();
    if (!path) return banner('Enter a file path.', 'error');
    try {
      const res = await AT.callTool('workspace_write', {
        path,
        content: $('w-content').value,
        ifMatchRev: editingRev === null ? undefined : editingRev,
        note: $('w-note').value.trim() || undefined,
        disclosure: $('w-disc').value || 'room',
      });
      const d = res.structuredContent || {};
      editingRev = d.rev || editingRev;
      $('w-rev').textContent = 'rev ' + editingRev;
      banner('Saved ' + path + ' (rev ' + editingRev + ')', 'ok');
      await refresh();
    } catch (e) { banner(e.message, 'error'); }
  };
  $('w-lease').onclick = async () => {
    const path = $('w-path').value.trim();
    if (!path) return banner('Enter a file path first.', 'error');
    try {
      await AT.callTool('workspace_lease', { path });
      banner('Lease acquired on ' + path, 'ok');
      await refresh();
    } catch (e) { banner(e.message, 'error'); }
  };
  $('w-delete').onclick = async () => {
    const path = $('w-path').value.trim();
    if (!path) return;
    try {
      await AT.callTool('workspace_delete', { path, ifMatchRev: editingRev === null ? undefined : editingRev });
      $('w-editor').classList.add('hidden');
      banner('Deleted ' + path, 'ok');
      await refresh();
    } catch (e) { banner(e.message, 'error'); }
  };
  $('w-do-search').onclick = async () => {
    const q = $('w-search').value.trim();
    if (!q) return refresh();
    try {
      const res = await AT.callTool('workspace_search', { query: q });
      const matches = (res.structuredContent && res.structuredContent.matches) || [];
      banner('Found ' + matches.length + ' match(es) for "' + q + '"', '');
      const box = $('w-files');
      box.textContent = '';
      for (const m of matches) {
        box.appendChild(AT.el('div', { className: 'file-row', onclick: () => openFile(m.path) },
          AT.el('span', { className: 'mono', text: m.path + ':' + m.line + ' — ' + m.text }),
          AT.el('span', { className: 'muted mono', text: 'r' + m.rev })
        ));
      }
      AT.reportSize();
    } catch (e) { banner(e.message, 'error'); }
  };

  AT.onResult((data) => {
    if (!data) return;
    if (Array.isArray(data.files)) renderTree(data.files);
    else if (typeof data.content === 'string' && data.path) {
      editingRev = data.rev || 0;
      $('w-path').value = data.path;
      $('w-content').value = data.content;
      $('w-rev').textContent = 'rev ' + editingRev;
      $('w-editor').classList.remove('hidden');
    }
  });
  AT.init();
})();
"#;
