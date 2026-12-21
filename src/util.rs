use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const ONLINE_MS: u64 = 60_000;

#[derive(Debug, Clone)]
pub struct AppError {
    pub status: u16,
    pub message: String,
    pub extra: Map<String, Value>,
}

impl AppError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            extra: Map::new(),
        }
    }

    pub fn with_extra(mut self, extra: Map<String, Value>) -> Self {
        self.extra = extra;
        self
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(400, msg)
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self::new(401, msg)
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(403, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(404, msg)
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(409, msg)
    }

    pub fn payload_too_large(msg: impl Into<String>) -> Self {
        Self::new(413, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(500, msg)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::internal(err.to_string())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(err: serde_json::Error) -> Self {
        Self::internal(err.to_string())
    }
}

pub type AppResult<T> = Result<T, AppError>;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    getrandom::getrandom(&mut buf).expect("OS CSPRNG unavailable");
    buf
}

pub fn random_id(prefix: &str, bytes: usize) -> String {
    format!("{prefix}{}", hex::encode(random_bytes(bytes)))
}

pub fn random_token() -> String {
    format!("at_{}", URL_SAFE_NO_PAD.encode(random_bytes(32)))
}

pub fn random_code() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes(12))
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn ct_eq_hex(a: &str, b: &str) -> bool {
    let Ok(ab) = hex::decode(a) else {
        return false;
    };
    let Ok(bb) = hex::decode(b) else {
        return false;
    };
    if ab.len() != bb.len() {
        return false;
    }
    ab.ct_eq(&bb).into()
}

pub fn encode_invite(url: &str, code: &str) -> String {
    let payload = serde_json::json!({ "u": url, "c": code }).to_string();
    format!("at1_{}", URL_SAFE_NO_PAD.encode(payload.as_bytes()))
}

#[derive(Debug, Clone)]
pub struct DecodedInvite {
    pub url: Option<String>,
    pub code: String,
}

pub fn decode_invite(invite: &str) -> AppResult<DecodedInvite> {
    let s = invite.trim();
    if s.is_empty() {
        return Err(AppError::bad_request("Invalid invite: empty"));
    }
    if let Some(encoded) = s.strip_prefix("at1_") {
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .map_err(|_| AppError::bad_request("Invalid invite code"))?;
        let val: Value = serde_json::from_slice(&bytes)
            .map_err(|_| AppError::bad_request("Invalid invite code"))?;
        let code = val
            .get("c")
            .and_then(|v| v.as_str())
            .filter(|c| !c.is_empty())
            .ok_or_else(|| AppError::bad_request("Invalid invite code"))?
            .to_string();
        let url = val
            .get("u")
            .and_then(|v| v.as_str())
            .filter(|u| !u.is_empty())
            .map(|u| u.to_string());
        return Ok(DecodedInvite { url, code });
    }
    if !(8..=64).contains(&s.len())
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(AppError::bad_request("Invalid invite code"));
    }
    Ok(DecodedInvite {
        url: None,
        code: s.to_string(),
    })
}

pub fn validate_name(name: &str) -> AppResult<String> {
    let clean = name.trim();
    if clean.is_empty() {
        return Err(AppError::bad_request("Name is required"));
    }
    if clean.chars().count() > 40 {
        return Err(AppError::bad_request("Name is too long (max 40 characters)"));
    }
    let mut chars = clean.chars();
    let first = chars.next().unwrap();
    if !(first.is_alphanumeric() || first == '_') {
        return Err(AppError::bad_request(
            "Name must start with a letter, number, or '_'",
        ));
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '-') {
        return Err(AppError::bad_request(
            "Name may only contain letters, numbers, '_', '.', '-'",
        ));
    }
    Ok(clean.to_string())
}

pub fn validate_room_name(name: &str) -> AppResult<String> {
    let clean = name.trim();
    if clean.is_empty() {
        return Err(AppError::bad_request("Room name is required"));
    }
    if clean.chars().count() > 60 {
        return Err(AppError::bad_request(
            "Room name is too long (max 60 characters)",
        ));
    }
    if clean.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request(
            "Room name contains control characters",
        ));
    }
    Ok(clean.to_string())
}

pub fn normalize_rel_path(input: &str, allow_trailing_slash: bool) -> AppResult<String> {
    if input.is_empty() {
        return Err(AppError::bad_request("Path is required"));
    }
    let p = if allow_trailing_slash {
        input.trim_end_matches('/')
    } else {
        input
    };
    if p.is_empty() {
        return Err(AppError::bad_request(format!("Invalid path \"{input}\"")));
    }
    if p.len() > 512 {
        return Err(AppError::bad_request("Path is too long (max 512 characters)"));
    }
    if p.contains('\\') {
        return Err(AppError::bad_request(format!(
            "Invalid path \"{input}\": use forward slashes"
        )));
    }
    if p.starts_with('/') {
        return Err(AppError::bad_request(format!(
            "Invalid path \"{input}\": must be relative"
        )));
    }
    if p.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("Path contains control characters"));
    }
    let parts: Vec<&str> = p.split('/').collect();
    for part in &parts {
        if part.is_empty() || *part == "." || *part == ".." {
            return Err(AppError::bad_request(format!("Invalid path \"{input}\"")));
        }
    }
    Ok(parts.join("/"))
}

pub fn is_binary_buffer(buf: &[u8]) -> bool {
    let limit = buf.len().min(8192);
    buf[..limit].contains(&0)
}

pub fn parse_bool(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some("") => false,
        Some(s) => !matches!(s.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
    }
}

pub fn set_mode_600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub fn create_dir_private(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_private(parent)?;
    }
    let suffix = hex::encode(random_bytes(4));
    let tmp = path.with_file_name(format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file"),
        std::process::id(),
        suffix
    ));
    let mut f = fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    set_mode_600(&tmp);
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn write_json_atomic<T: Serialize>(path: &Path, obj: &T) -> AppResult<()> {
    let mut data = serde_json::to_vec_pretty(obj)?;
    data.push(b'\n');
    write_bytes_atomic(path, &data)?;
    Ok(())
}

pub fn format_iso_utc(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = day_secs / 3600;
    let mm = (day_secs % 3600) / 60;
    let ss = day_secs % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

pub fn format_clock(ms: u64) -> String {
    if ms == 0 {
        return "--:--".to_string();
    }
    let secs = (ms / 1000) as i64;
    let day_secs = secs.rem_euclid(86_400);
    let hh = day_secs / 3600;
    let mm = (day_secs % 3600) / 60;
    format!("{hh:02}:{mm:02}")
}

// Howard Hinnant's civil_from_days algorithm (UTC).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m as u32, d as u32)
}

#[derive(Debug, Default)]
pub struct ParsedArgs {
    pub positionals: Vec<String>,
    pub values: HashMap<String, String>,
    pub bools: HashSet<String>,
}

impl ParsedArgs {
    pub fn flag(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(|s| s.as_str())
    }

    pub fn has(&self, key: &str) -> bool {
        self.bools.contains(key)
    }
}

pub fn parse_args(argv: &[String], bool_flags: &[&str]) -> AppResult<ParsedArgs> {
    let known_bools: HashSet<&str> = bool_flags.iter().copied().collect();
    let mut out = ParsedArgs::default();
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            out.positionals.extend(argv[i + 1..].iter().cloned());
            break;
        }
        if arg == "-h" {
            out.bools.insert("help".to_string());
            i += 1;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let (key, explicit_val) = match rest.find('=') {
                Some(eq) => (&rest[..eq], Some(&rest[eq + 1..])),
                None => (rest, None),
            };
            if known_bools.contains(key) {
                match explicit_val {
                    None => {
                        out.bools.insert(key.to_string());
                    }
                    Some(v) => {
                        let lower = v.to_ascii_lowercase();
                        match lower.as_str() {
                            "1" | "true" | "yes" | "on" => {
                                out.bools.insert(key.to_string());
                            }
                            "0" | "false" | "no" | "off" => {
                                out.bools.remove(key);
                            }
                            _ => {
                                return Err(AppError::bad_request(format!(
                                    "Flag --{key} does not take value \"{v}\""
                                )));
                            }
                        }
                    }
                }
                i += 1;
                continue;
            }
            let val = match explicit_val {
                Some(v) => v.to_string(),
                None => {
                    let Some(next) = argv.get(i + 1) else {
                        return Err(AppError::bad_request(format!(
                            "Flag --{key} requires a value"
                        )));
                    };
                    if next.starts_with("--") && next.len() > 2 {
                        return Err(AppError::bad_request(format!(
                            "Flag --{key} requires a value"
                        )));
                    }
                    i += 1;
                    next.clone()
                }
            };
            out.values.insert(key.to_string(), val);
            i += 1;
            continue;
        }
        out.positionals.push(arg.clone());
        i += 1;
    }
    Ok(out)
}
