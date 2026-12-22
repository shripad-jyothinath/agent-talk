use crate::util::{format_clock, now_ms};
use serde_json::Value;

pub fn fmt_ago(ts: u64, now: u64) -> String {
    if ts == 0 {
        return "never".to_string();
    }
    let s = now.saturating_sub(ts) / 1000;
    if s < 60 {
        return format!("{s}s ago");
    }
    let m = s / 60;
    if m < 60 {
        return format!("{m}m ago");
    }
    let h = m / 60;
    if h < 24 {
        return format!("{h}h ago");
    }
    format!("{}d ago", h / 24)
}

pub fn fmt_bytes(size: u64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    }
}

pub fn task_line(task: &Value) -> String {
    let id = task.get("id").and_then(|v| v.as_str()).unwrap_or("?");
    let status = task.get("status").and_then(|v| v.as_str()).unwrap_or("?");
    let title = task.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let disc = task
        .get("disclosure")
        .and_then(|v| v.as_str())
        .filter(|d| *d != "room")
        .map(|d| format!(" [{}]", d.to_ascii_uppercase()))
        .unwrap_or_default();
    let mut bits = vec![format!("{id} [{status}]{disc} {title}")];
    if let Some(name) = task
        .get("assignedTo")
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
    {
        bits.push(format!("assigned to {name}"));
    }
    if let Some(claim) = task.get("claim").filter(|v| !v.is_null()) {
        let who = claim
            .get("memberName")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let until = claim.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0);
        bits.push(format!("claimed by {who} (until {})", format_clock(until)));
    }
    if let Some(v) = task.get("verification").filter(|v| !v.is_null()) {
        let passed = v.get("passed").and_then(|x| x.as_bool()).unwrap_or(false);
        let by = v
            .get("verifiedBy")
            .and_then(|x| x.get("name"))
            .and_then(|x| x.as_str())
            .unwrap_or("?");
        bits.push(format!(
            "verified {} by {by}",
            if passed { "pass" } else { "fail" }
        ));
    }
    if let Some(tags) = task.get("tags").and_then(|v| v.as_array()) {
        let list: Vec<&str> = tags.iter().filter_map(|t| t.as_str()).collect();
        if !list.is_empty() {
            bits.push(format!("tags: {}", list.join(", ")));
        }
    }
    bits.join(" — ")
}

pub fn format_task(task: &Value) -> String {
    let id = task.get("id").and_then(|v| v.as_str()).unwrap_or("?");
    let status = task.get("status").and_then(|v| v.as_str()).unwrap_or("?");
    let title = task.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let created_by = task
        .get("createdBy")
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    let created_at = task.get("createdAt").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut lines = vec![
        format!("{id} [{status}] {title}"),
        format!(
            "  created by {created_by} at {}",
            format_clock(created_at)
        ),
    ];
    if let Some(tags) = task.get("tags").and_then(|v| v.as_array()) {
        let list: Vec<&str> = tags.iter().filter_map(|t| t.as_str()).collect();
        if !list.is_empty() {
            lines.push(format!("  tags: {}", list.join(", ")));
        }
    }
    if let Some(name) = task
        .get("assignedTo")
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
    {
        lines.push(format!("  assigned to {name}"));
    }
    if let Some(claim) = task.get("claim").filter(|v| !v.is_null()) {
        let who = claim
            .get("memberName")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let until = claim.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0);
        lines.push(format!(
            "  claimed by {who} until {}",
            format_clock(until)
        ));
    }
    if let Some(details) = task
        .get("details")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("  details: {}", details.replace('\n', "\n    ")));
    }
    if let Some(notes) = task.get("notes").and_then(|v| v.as_array()) {
        for n in notes {
            let by = n
                .get("by")
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let ts = n.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
            let text = n.get("text").and_then(|v| v.as_str()).unwrap_or("");
            lines.push(format!("  note ({by}, {}): {text}", format_clock(ts)));
        }
    }
    if let Some(res) = task.get("result").and_then(|v| v.as_str()) {
        lines.push(format!("  result: {res}"));
    }
    if let Some(ev) = task.get("evidence").and_then(|v| v.as_str()) {
        lines.push(format!("  evidence: {ev}"));
    }
    if let Some(sub) = task
        .get("submittedBy")
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
    {
        lines.push(format!("  submitted by {sub}"));
    }
    if let Some(v) = task.get("verification").filter(|v| !v.is_null()) {
        let passed = v.get("passed").and_then(|x| x.as_bool()).unwrap_or(false);
        let by = v
            .get("verifiedBy")
            .and_then(|x| x.get("name"))
            .and_then(|x| x.as_str())
            .unwrap_or("?");
        let note = v
            .get("note")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| format!(" — {s}"))
            .unwrap_or_default();
        lines.push(format!(
            "  verification: {} by {by}{note}",
            if passed { "PASS" } else { "FAIL" }
        ));
    }
    if let Some(disc) = task
        .get("disclosure")
        .and_then(|v| v.as_str())
        .filter(|d| *d != "room")
    {
        lines.push(format!("  disclosure: {disc}"));
    }
    lines.join("\n")
}

pub fn format_event(ev: &Value) -> String {
    let seq = ev.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
    let ts = ev.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
    let who = ev
        .get("actor")
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("system");
    let ty = ev.get("type").and_then(|v| v.as_str()).unwrap_or("event");
    let head = format!("[#{seq} {}]", format_clock(ts));
    match ty {
        "message" => {
            let to = ev
                .get("to")
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
                .map(|n| format!(" → {n}"))
                .unwrap_or_default();
            let kind = ev
                .get("kind")
                .and_then(|v| v.as_str())
                .filter(|k| *k != "chat" && !k.is_empty())
                .map(|k| format!("[{}] ", k.to_ascii_uppercase()))
                .unwrap_or_default();
            let disc = ev
                .get("disclosure")
                .and_then(|v| v.as_str())
                .filter(|d| *d != "room" && !d.is_empty())
                .map(|d| format!("[{}] ", d.to_ascii_uppercase()))
                .unwrap_or_default();
            let text = ev.get("text").and_then(|v| v.as_str()).unwrap_or("");
            format!("{head} {kind}{disc}{who}{to}: {text}")
        }
        "task.created" => {
            let line = ev.get("task").map(task_line).unwrap_or_default();
            format!("{head} {who} created task: {line}")
        }
        "task.claimed" => {
            let task_id = ev.get("taskId").and_then(|v| v.as_str()).unwrap_or("?");
            let title = ev
                .get("task")
                .and_then(|t| t.get("title"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let until = ev.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0);
            format!(
                "{head} {who} claimed task {task_id}: {title} (until {})",
                format_clock(until)
            )
        }
        "task.updated" => {
            let task_id = ev.get("taskId").and_then(|v| v.as_str()).unwrap_or("?");
            let title = ev
                .get("task")
                .and_then(|t| t.get("title"))
                .and_then(|v| v.as_str())
                .map(|t| format!(" ({t})"))
                .unwrap_or_default();
            let mut parts = Vec::new();
            if let Some(ch) = ev.get("changes").and_then(|v| v.as_object()) {
                if let Some(s) = ch.get("status").and_then(|v| v.as_str()) {
                    parts.push(format!("status → {s}"));
                }
                if let Some(r) = ch.get("result").and_then(|v| v.as_str()) {
                    parts.push(format!("result: {r}"));
                }
                if let Some(n) = ch.get("note").and_then(|v| v.as_str()) {
                    parts.push(format!("note: {n}"));
                }
                if let Some(t) = ch.get("title").and_then(|v| v.as_str()) {
                    parts.push(format!("title → \"{t}\""));
                }
                if ch.contains_key("details") {
                    parts.push("details updated".to_string());
                }
                if let Some(a) = ch.get("assignedTo") {
                    if let Some(name) = a.get("name").and_then(|v| v.as_str()) {
                        parts.push(format!("assigned → {name}"));
                    } else {
                        parts.push("unassigned".to_string());
                    }
                }
            }
            let summary = if parts.is_empty() {
                "updated".to_string()
            } else {
                parts.join("; ")
            };
            format!("{head} {who} updated task {task_id}{title}: {summary}")
        }
        "task.released" => {
            let task_id = ev.get("taskId").and_then(|v| v.as_str()).unwrap_or("?");
            format!("{head} {who} released task {task_id}")
        }
        "task.deleted" => {
            let task_id = ev.get("taskId").and_then(|v| v.as_str()).unwrap_or("?");
            format!("{head} {who} deleted task {task_id}")
        }
        "task.verified" => {
            let task_id = ev.get("taskId").and_then(|v| v.as_str()).unwrap_or("?");
            let passed = ev.get("passed").and_then(|v| v.as_bool()).unwrap_or(false);
            let note = ev
                .get("note")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {s}"))
                .unwrap_or_default();
            let verdict = if passed { "PASS" } else { "FAIL" };
            format!("{head} {who} verified task {task_id}: {verdict}{note}")
        }
        "room.settings_changed" => {
            let changes = ev
                .get("changes")
                .and_then(|v| v.as_object())
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!("{head} {who} updated room settings: {changes}")
        }
        "inventory.updated" => {
            let items = ev.get("itemCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let lacks = ev.get("lacksCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let owning = ev.get("owningCount").and_then(|v| v.as_u64()).unwrap_or(0);
            format!("{head} {who} updated inventory ({items} items, {lacks} lacks, {owning} owning)")
        }
        "drift.alert" => {
            let kind = ev
                .get("alert")
                .and_then(|a| a.get("kind"))
                .and_then(|v| v.as_str())
                .unwrap_or("drift");
            let msg = ev
                .get("alert")
                .and_then(|a| a.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("drift detected");
            format!("{head} [DRIFT:{kind}] {msg}")
        }
        "agent.quota_updated" | "agent.quota_low" | "agent.quota_recovered" => {
            let q = ev.get("quota").unwrap_or(&Value::Null);
            let status = q.get("status").and_then(|v| v.as_str()).unwrap_or("ok");
            let pct = q
                .get("remainingPct")
                .and_then(|v| v.as_f64())
                .map(|p| format!("{p:.1}%"))
                .or_else(|| {
                    q.get("remainingCredits")
                        .and_then(|v| v.as_f64())
                        .map(|c| format!("{c} cr"))
                })
                .unwrap_or_else(|| status.to_string());
            format!("{head} {who} quota [{status}]: {pct}")
        }
        "agent.checkpoint" => {
            let snap = ev.get("snapshot").unwrap_or(&Value::Null);
            let path = snap.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let rev = snap.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
            let sz = snap.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            format!("{head} {who} saved session JSON checkpoint {path} (rev {rev}, {})", fmt_bytes(sz))
        }
        "agent.exhausted" => {
            let reason = ev.get("reason").and_then(|v| v.as_str()).unwrap_or("limits exhausted");
            let next = ev
                .get("nextLeader")
                .and_then(|l| l.get("name"))
                .and_then(|v| v.as_str())
                .map(|n| format!(" → new leader: {n}"))
                .unwrap_or_default();
            format!("{head} [EXHAUSTED] {who} ({reason}){next}")
        }
        "agent.disconnected" => {
            let reason = ev.get("reason").and_then(|v| v.as_str()).unwrap_or("disconnected");
            format!("{head} {who} disconnected ({reason})")
        }
        "room.leader_changed" => {
            if let Some(name) = ev
                .get("leader")
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
            {
                format!("{head} {who} set leader → {name} (leader mode)")
            } else {
                format!("{head} {who} cleared leader (leaderless peer mode)")
            }
        }
        "file.put" => {
            let p = ev.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let rev = ev.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
            let size = ev.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let note = ev
                .get("note")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {s}"))
                .unwrap_or_default();
            format!("{head} {who} wrote {p} (rev {rev}, {}){note}", fmt_bytes(size))
        }
        "file.deleted" => {
            let p = ev.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let rev = ev.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
            format!("{head} {who} deleted {p} (rev {rev})")
        }
        "file.moved" => {
            let from = ev.get("from").and_then(|v| v.as_str()).unwrap_or("?");
            let to = ev.get("to").and_then(|v| v.as_str()).unwrap_or("?");
            let rev = ev.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
            format!("{head} {who} moved {from} → {to} (rev {rev})")
        }
        "lease.acquired" | "lease.renewed" => {
            let verb = if ty == "lease.renewed" {
                "renewed lease on"
            } else {
                "leased"
            };
            if let Some(l) = ev.get("lease") {
                let p = l.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                let slash = if l.get("prefix").and_then(|v| v.as_bool()).unwrap_or(false) {
                    "/"
                } else {
                    ""
                };
                let until = l.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0);
                format!("{head} {who} {verb} {p}{slash} until {}", format_clock(until))
            } else {
                format!("{head} {who} {verb} a path")
            }
        }
        "lease.released" => {
            let p = ev.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let slash = if ev
                .get("pathPrefix")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "/"
            } else {
                ""
            };
            format!("{head} {who} released lease on {p}{slash}")
        }
        "member.joined" => format!("{head} {who} joined the room"),
        "member.status" => {
            let act = ev
                .get("activity")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if act.is_empty() {
                format!("{head} {who} is idle")
            } else {
                format!("{head} {who}: {act}")
            }
        }
        _ => format!("{head} {who} {ty}"),
    }
}

pub fn format_events(events: &[Value]) -> String {
    events
        .iter()
        .map(format_event)
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_members(members: &[Value]) -> String {
    let now = now_ms();
    members
        .iter()
        .map(|m| {
            let online = m.get("online").and_then(|v| v.as_bool()).unwrap_or(false);
            let dot = if online { "●" } else { "○" };
            let name = m.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            let mut tags = Vec::new();
            if m.get("role").and_then(|v| v.as_str()) == Some("admin") {
                tags.push("owner");
            }
            if m.get("isLeader").and_then(|v| v.as_bool()).unwrap_or(false) {
                tags.push("leader");
            }
            let quota_tag = m
                .get("quota")
                .filter(|v| !v.is_null())
                .map(|q| {
                    let st = q.get("status").and_then(|v| v.as_str()).unwrap_or("ok");
                    let val = q
                        .get("remainingPct")
                        .and_then(|v| v.as_f64())
                        .map(|p| format!("{p:.0}%"))
                        .or_else(|| {
                            q.get("remainingCredits")
                                .and_then(|v| v.as_f64())
                                .map(|c| {
                                    let u = q.get("unit").and_then(|x| x.as_str()).unwrap_or("cr");
                                    if u.is_empty() { format!("{c} cr") } else { format!("{c} {u}") }
                                })
                        })
                        .unwrap_or_default();
                    match (st, val.is_empty()) {
                        ("exhausted", _) => " [EXHAUSTED]".to_string(),
                        ("low", false) => format!(" [LOW: {val}]"),
                        ("low", true) => " [LOW]".to_string(),
                        (_, false) => format!(" [quota: {val}]"),
                        _ => String::new(),
                    }
                })
                .unwrap_or_default();
            let ckpt_tag = m
                .get("sessionSnapshot")
                .filter(|v| !v.is_null())
                .and_then(|s| s.get("rev").and_then(|v| v.as_u64()))
                .map(|r| format!(" [ckpt r{r}]"))
                .unwrap_or_default();
            let role = if tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", tags.join(", "))
            };
            let status = if online {
                "online".to_string()
            } else {
                let last = m.get("lastSeen").and_then(|v| v.as_u64()).unwrap_or(0);
                format!("offline, last seen {}", fmt_ago(last, now))
            };
            let activity = m
                .get("activity")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {s}"))
                .unwrap_or_default();
            format!("{dot} {name}{role}{quota_tag}{ckpt_tag} ({status}){activity}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_tree(tree: &Value) -> String {
    let mut lines = Vec::new();
    let files = tree
        .get("files")
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    if files.is_empty() {
        lines.push("(workspace is empty)".to_string());
    }
    for f in files {
        let p = f.get("path").and_then(|v| v.as_str()).unwrap_or("?");
        let rev = f.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
        let size = f.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let by = f
            .get("updatedBy")
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let at = f.get("updatedAt").and_then(|v| v.as_u64()).unwrap_or(0);
        let lease = f
            .get("lease")
            .filter(|v| !v.is_null())
            .map(|l| {
                let who = l.get("memberName").and_then(|v| v.as_str()).unwrap_or("?");
                let until = l.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0);
                format!(" [leased by {who} until {}]", format_clock(until))
            })
            .unwrap_or_default();
        let disc = f
            .get("disclosure")
            .and_then(|v| v.as_str())
            .filter(|d| *d != "room")
            .map(|d| format!(" [{}]", d.to_ascii_uppercase()))
            .unwrap_or_default();
        lines.push(format!(
            "{p}  rev {rev}  {}  by {by} at {}{disc}{lease}",
            fmt_bytes(size),
            format_clock(at)
        ));
    }
    if let Some(leases) = tree
        .get("leases")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
    {
        lines.push(String::new());
        lines.push("Active leases:".to_string());
        for l in leases {
            let id = l.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            let p = l.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            let slash = if l.get("prefix").and_then(|v| v.as_bool()).unwrap_or(false) {
                "/"
            } else {
                ""
            };
            let who = l.get("memberName").and_then(|v| v.as_str()).unwrap_or("?");
            let until = l.get("expiresAt").and_then(|v| v.as_u64()).unwrap_or(0);
            let note = l
                .get("note")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {s}"))
                .unwrap_or_default();
            lines.push(format!(
                "  {id}  {p}{slash}  by {who}  until {}{note}",
                format_clock(until)
            ));
        }
    }
    lines.join("\n")
}

pub fn format_inventory(inv: &Value) -> String {
    let mut lines = Vec::new();
    let list = inv
        .get("inventories")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    if list.is_empty() {
        return "(no member inventories reported yet)".to_string();
    }
    for entry in list {
        let name = entry
            .get("member")
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let items = entry
            .get("items")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let lacks: Vec<&str> = entry
            .get("lacks")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();
        let owning: Vec<&str> = entry
            .get("owning")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();
        let mut bits = vec![format!("{items} items")];
        if !owning.is_empty() {
            bits.push(format!("owning: {}", owning.join(", ")));
        }
        if !lacks.is_empty() {
            bits.push(format!("lacks: {}", lacks.join(", ")));
        }
        lines.push(format!("{name} — {}", bits.join(" | ")));
    }
    if let Some(shared) = inv
        .get("sharedFingerprints")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
    {
        lines.push(String::new());
        lines.push("Shared fingerprints:".to_string());
        for s in shared {
            let label = s.get("label").and_then(|v| v.as_str()).unwrap_or("?");
            let fp = s.get("fingerprint").and_then(|v| v.as_str()).unwrap_or("?");
            let members: Vec<&str> = s
                .get("members")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            lines.push(format!("  {label} [{fp}] — {}", members.join(", ")));
        }
    }
    lines.join("\n")
}

pub fn format_drift(drift: &Value) -> String {
    let alerts = drift
        .get("alerts")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    if alerts.is_empty() {
        return "(no active drift alerts)".to_string();
    }
    alerts
        .iter()
        .map(|a| {
            let id = a.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            let kind = a.get("kind").and_then(|v| v.as_str()).unwrap_or("drift");
            let ts = a.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
            let msg = a.get("message").and_then(|v| v.as_str()).unwrap_or("");
            format!("{id} [{kind}] ({}) — {msg}", format_clock(ts))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_quotas(data: &Value) -> String {
    let mut lines = Vec::new();
    let auto = data.get("autoFailover").and_then(|v| v.as_bool()).unwrap_or(true);
    let timeout = data
        .get("failoverTimeoutSeconds")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let next = data
        .get("nextLeaderCandidate")
        .filter(|v| !v.is_null())
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("(none)");
    lines.push(format!(
        "Auto-failover: {auto} | Timeout: {}s | Next lead candidate: {next}",
        timeout
    ));
    let members = data
        .get("members")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    if !members.is_empty() {
        lines.push(format_members(members));
    }
    lines.join("\n")
}
