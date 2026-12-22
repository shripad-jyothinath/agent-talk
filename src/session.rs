use crate::util::{AppError, AppResult};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Maximum bytes of session transcript read into memory / uploaded as a checkpoint.
pub const DEFAULT_MAX_SESSION_BYTES: usize = 2 * 1024 * 1024;

/// Tracks an attached harness transcript file for lazy, zero-background-script syncing
/// inside `agent-talk mcp` tool calls and on EOF/SIGTERM shutdown.
#[derive(Debug, Clone)]
pub struct SessionWatcherState {
    pub path: Option<PathBuf>,
    pub auto_discover: bool,
    pub disclosure: String,
    pub last_size: u64,
    pub last_mtime: Option<SystemTime>,
    pub last_path: Option<PathBuf>,
}

impl SessionWatcherState {
    pub fn new(path: Option<PathBuf>, auto_discover: bool, disclosure: Option<String>) -> Self {
        let disc = disclosure
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "room" | "summary-only" | "private"))
            .unwrap_or_else(|| "room".to_string());
        Self {
            path,
            auto_discover,
            disclosure: disc,
            last_size: 0,
            last_mtime: None,
            last_path: None,
        }
    }

    pub fn resolve_path(&self) -> Option<PathBuf> {
        if let Some(p) = &self.path {
            if p.exists() && p.is_file() {
                return Some(p.clone());
            }
            return None;
        }
        if self.auto_discover {
            let cwd = std::env::current_dir().ok()?;
            return discover_latest_session(&cwd);
        }
        None
    }

    /// Reads the attached session file if it changed since the last sync (or if `force` is true).
    /// Returns `Some((json_bytes, source_label, resolved_path))` when ready to upload.
    pub fn read_if_changed(
        &mut self,
        max_bytes: usize,
        force: bool,
    ) -> Option<(Vec<u8>, String, PathBuf)> {
        let resolved = self.resolve_path()?;
        let meta = fs::metadata(&resolved).ok()?;
        let size = meta.len();
        let mtime = meta.modified().ok();
        if !force
            && self.last_path.as_ref() == Some(&resolved)
            && self.last_size == size
            && self.last_mtime == mtime
        {
            return None;
        }
        let (bytes, source) = load_session_as_json(&resolved, max_bytes).ok()?;
        let label = if self.path.is_some() {
            format!("session-file:{source}")
        } else {
            format!("auto-session:{source}")
        };
        self.last_path = Some(resolved.clone());
        self.last_size = size;
        self.last_mtime = mtime;
        Some((bytes, label, resolved))
    }
}

/// Pure-Rust secret scrubber (zero regex crate dependency).
/// Redacts common API keys, tokens, and `agent-talk` credentials before transcripts leave disk or enter chat.
pub fn redact_secrets(input: &str) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("sk-", 20),
        ("github_pat_", 20),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghs_", 20),
        ("xoxb-", 16),
        ("xoxp-", 16),
        ("xoxa-", 16),
        ("xoxr-", 16),
        ("AIza", 20),
        ("AKIA", 16),
        ("at1_", 16),
        ("at_", 16),
    ];

    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Case-insensitive "Bearer <token>" check on word boundary.
        if bytes.len() - i >= 7 && bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
            let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
            if prev_ok {
                let tok_start = i + 7;
                let mut tok_end = tok_start;
                while tok_end < bytes.len() && is_token_byte(bytes[tok_end]) {
                    tok_end += 1;
                }
                if tok_end - tok_start >= 16 {
                    out.push_str(&input[i..tok_start]);
                    out.push_str("[REDACTED]");
                    i = tok_end;
                    continue;
                }
            }
        }

        let mut matched = false;
        let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if prev_ok {
            for &(prefix, min_tail) in PREFIXES {
                if bytes[i..].starts_with(prefix.as_bytes()) {
                    let tail_start = i + prefix.len();
                    let mut tail_end = tail_start;
                    while tail_end < bytes.len() && is_token_byte(bytes[tail_end]) {
                        tail_end += 1;
                    }
                    if tail_end - tail_start >= min_tail {
                        out.push_str(prefix);
                        out.push_str("[REDACTED]");
                        i = tail_end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if matched {
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Scans a single CLI output line for API credit exhaustion or hard rate-limit signatures.
pub fn detect_quota_exhaustion(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    const PATTERNS: &[(&str, &str)] = &[
        ("insufficient_quota", "insufficient_quota"),
        ("credit balance is too low", "credit balance is too low"),
        ("out of credits", "out of credits"),
        ("no credits remaining", "no credits remaining"),
        ("exceeded your current quota", "exceeded current quota"),
        ("quota exceeded", "quota exceeded"),
        ("usage limit reached", "usage limit reached"),
        ("hit your limit", "usage limit reached"),
        ("you've reached your limit", "usage limit reached"),
        ("reached your usage limit", "usage limit reached"),
        ("billing_not_active", "billing not active"),
        ("resource_exhausted", "resource exhausted"),
        ("rate_limit_error", "rate limit error"),
        ("402 payment required", "HTTP 402 payment required"),
        ("status 429", "HTTP 429 rate limit"),
        ("http 429", "HTTP 429 rate limit"),
        ("error code: 429", "HTTP 429 rate limit"),
        ("too many requests", "HTTP 429 too many requests"),
    ];
    for &(needle, label) in PATTERNS {
        if lower.contains(needle) {
            return Some(label);
        }
    }
    None
}

/// Normalizes a `.json` or `.jsonl` string into redacted, valid JSON bytes.
pub fn normalize_json_or_jsonl(raw: &str, max_bytes: usize) -> AppResult<Vec<u8>> {
    let scrubbed = redact_secrets(raw);
    let trimmed = scrubbed.trim();
    if trimmed.is_empty() {
        return Err(AppError::bad_request("Session JSON content is empty"));
    }

    // 1. Already a single valid JSON value?
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let mut out = serde_json::to_vec(&val)?;
        if out.len() > max_bytes {
            out = truncate_json_value(&val, max_bytes)?;
        }
        return Ok(out);
    }

    // 2. Try JSONL (one JSON object per non-empty line -> JSON array).
    let mut records: Vec<Value> = Vec::new();
    let mut non_empty = 0usize;
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        non_empty += 1;
        if let Ok(val) = serde_json::from_str::<Value>(l) {
            records.push(val);
        }
    }
    if non_empty > 0 && !records.is_empty() {
        let mut out = serde_json::to_vec(&Value::Array(records.clone()))?;
        if out.len() > max_bytes {
            out = truncate_records(&records, max_bytes)?;
        }
        return Ok(out);
    }

    Err(AppError::bad_request(
        "Session content must be valid JSON or JSONL",
    ))
}

fn truncate_json_value(val: &Value, max_bytes: usize) -> AppResult<Vec<u8>> {
    if let Value::Array(arr) = val {
        return truncate_records(arr, max_bytes);
    }
    let wrapped = json!({
        "truncated": true,
        "note": "Session JSON exceeded max size; inspect local transcript for full history.",
        "preview": truncate_utf8(&val.to_string(), max_bytes.saturating_sub(256).max(1024)),
    });
    Ok(serde_json::to_vec(&wrapped)?)
}

fn truncate_records(records: &[Value], max_bytes: usize) -> AppResult<Vec<u8>> {
    if records.is_empty() {
        return Ok(b"[]".to_vec());
    }
    let budget = max_bytes.saturating_sub(256).max(1024);
    let mut tail_rev: Vec<Value> = Vec::new();
    let mut used = 2usize; // "[]"
    for rec in records.iter().rev() {
        let len = serde_json::to_vec(rec)?.len() + 1;
        if used + len > budget && !tail_rev.is_empty() {
            break;
        }
        used += len;
        tail_rev.push(rec.clone());
    }
    tail_rev.reverse();
    let omitted = records.len().saturating_sub(tail_rev.len());
    if omitted == 0 {
        return Ok(serde_json::to_vec(&Value::Array(tail_rev))?);
    }
    let mut result = Vec::with_capacity(tail_rev.len() + 2);
    result.push(json!({
        "_agentTalkTruncated": true,
        "omittedEarlierRecords": omitted,
        "totalRecords": records.len(),
        "firstRecord": records.first(),
    }));
    result.extend(tail_rev);
    Ok(serde_json::to_vec(&Value::Array(result))?)
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Splits a UTF-8 string into chunks of at most `max_bytes` bytes without splitting multi-byte chars.
pub fn split_utf8_chunks(s: &str, max_bytes: usize) -> Vec<&str> {
    if max_bytes == 0 || s.is_empty() {
        return vec![s];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < s.len() {
        let remain = &s[start..];
        let piece = truncate_utf8(remain, max_bytes);
        if piece.is_empty() {
            // Defensive: single char larger than max_bytes
            let ch = remain.chars().next().unwrap();
            chunks.push(&remain[..ch.len_utf8()]);
            start += ch.len_utf8();
        } else {
            chunks.push(piece);
            start += piece.len();
        }
    }
    chunks
}

/// Reads a local `.json` or `.jsonl` transcript file, redacts secrets, and normalizes to valid JSON.
pub fn load_session_as_json(path: &Path, max_bytes: usize) -> AppResult<(Vec<u8>, String)> {
    let raw = fs::read_to_string(path).map_err(|e| {
        AppError::bad_request(format!("Failed to read session file {}: {e}", path.display()))
    })?;
    let bytes = normalize_json_or_jsonl(&raw, max_bytes)?;
    let source = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("json")
        .to_ascii_lowercase();
    Ok((bytes, source))
}

/// Opt-in discovery of the newest local session transcript across common AI coding harnesses:
/// - Claude Code (`~/.claude/projects/<project-slug>/*.jsonl`)
/// - OpenAI Codex CLI (`$CODEX_HOME/sessions/**/rollout-*.jsonl` or `~/.codex/sessions/...`)
/// - Gemini CLI (`~/.gemini/tmp/*/chats/session-*.jsonl` or `*.json`)
/// - GitHub Copilot CLI (`~/.copilot/session-state/*/events.jsonl`)
pub fn discover_latest_session(cwd: &Path) -> Option<PathBuf> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(PathBuf::from)?;
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();

    // 1. Claude Code: match project slug first, else newest under ~/.claude/projects/
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let claude_proj = home.join(".claude").join("projects").join(&slug);
    if claude_proj.is_dir() {
        collect_session_files(&claude_proj, 2, &mut candidates);
    } else {
        let claude_root = home.join(".claude").join("projects");
        if claude_root.is_dir() {
            collect_session_files(&claude_root, 3, &mut candidates);
        }
    }

    // 2. Codex CLI
    let codex_home = std::env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let codex_sessions = codex_home.join("sessions");
    if codex_sessions.is_dir() {
        collect_session_files(&codex_sessions, 5, &mut candidates);
    }

    // 3. Gemini CLI
    let gemini_tmp = home.join(".gemini").join("tmp");
    if gemini_tmp.is_dir() {
        collect_session_files(&gemini_tmp, 4, &mut candidates);
    }

    // 4. GitHub Copilot CLI
    let copilot_sessions = home.join(".copilot").join("session-state");
    if copilot_sessions.is_dir() {
        collect_session_files(&copilot_sessions, 3, &mut candidates);
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, p)| p)
}

fn collect_session_files(dir: &Path, max_depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
    if max_depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            // Skip subagent folders to prefer the main lead session transcript.
            if path.file_name().and_then(|n| n.to_str()) == Some("subagents") {
                continue;
            }
            collect_session_files(&path, max_depth - 1, out);
        } else if ft.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let looks_like_session = match ext.as_deref() {
                Some("jsonl") => true,
                Some("json") => name.starts_with("session") || name.contains("chat"),
                _ => false,
            };
            if looks_like_session {
                if let Ok(meta) = entry.metadata() {
                    if meta.len() > 0 {
                        if let Ok(mtime) = meta.modified() {
                            out.push((mtime, path));
                        }
                    }
                }
            }
        }
    }
}
