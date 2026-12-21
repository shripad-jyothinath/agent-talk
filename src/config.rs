use crate::util::{write_json_atomic, AppError, AppResult, ParsedArgs};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    pub hubs: BTreeMap<String, HubEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub url: String,
    pub token: String,
    pub room_id: String,
    pub room_name: String,
    pub member_id: String,
    pub member_name: String,
    #[serde(default)]
    pub hub_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubEntry {
    pub url: String,
    #[serde(default)]
    pub public_url: Option<String>,
    pub admin_token: String,
    #[serde(default)]
    pub default_room_id: Option<String>,
    #[serde(default)]
    pub data_dir: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedHub {
    pub alias: String,
    pub url: String,
    pub public_url: Option<String>,
    pub admin_token: String,
    pub default_room_id: Option<String>,
}

pub fn home_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("AGENT_TALK_HOME") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".agent-talk");
        }
    }
    PathBuf::from(".agent-talk")
}

pub fn config_path() -> PathBuf {
    home_dir().join("config.json")
}

pub fn load_config() -> Config {
    let path = config_path();
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &Config) -> AppResult<()> {
    write_json_atomic(&config_path(), cfg)
}

pub fn resolve_profile_name(flag: Option<&str>) -> String {
    if let Some(f) = flag {
        if !f.is_empty() {
            return f.to_string();
        }
    }
    if let Ok(env_p) = std::env::var("AGENT_TALK_PROFILE") {
        if !env_p.trim().is_empty() {
            return env_p;
        }
    }
    "default".to_string()
}

pub fn get_profile(flag: Option<&str>) -> AppResult<(String, Profile)> {
    let name = resolve_profile_name(flag);
    let cfg = load_config();
    let profile = cfg.profiles.get(&name).cloned().ok_or_else(|| {
        AppError::bad_request(format!(
            "No agent-talk profile \"{name}\". Join a room first with: agent-talk join <invite> --name <your-agent-name>"
        ))
    })?;
    Ok((name, profile))
}

pub fn save_profile(name: &str, profile: Profile) -> AppResult<()> {
    let mut cfg = load_config();
    cfg.profiles.insert(name.to_string(), profile);
    save_config(&cfg)
}

pub fn register_hub(alias: &str, hub: HubEntry) -> AppResult<()> {
    let mut cfg = load_config();
    cfg.hubs.insert(alias.to_string(), hub);
    save_config(&cfg)
}

pub fn resolve_hub(args: &ParsedArgs) -> AppResult<ResolvedHub> {
    let cfg = load_config();
    if let Some(hub_flag) = args.flag("hub") {
        if hub_flag.starts_with("http://") || hub_flag.starts_with("https://") {
            let url = hub_flag.trim_end_matches('/').to_string();
            let admin_token = args
                .flag("token")
                .map(|s| s.to_string())
                .or_else(|| std::env::var("AGENT_TALK_ADMIN_TOKEN").ok())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::bad_request(
                        "Pass --token <admin token> (or set AGENT_TALK_ADMIN_TOKEN) when giving a hub URL directly",
                    )
                })?;
            return Ok(ResolvedHub {
                alias: url.clone(),
                url,
                public_url: None,
                admin_token,
                default_room_id: None,
            });
        }
        let entry = cfg.hubs.get(hub_flag).ok_or_else(|| {
            let known: Vec<&str> = cfg.hubs.keys().map(|s| s.as_str()).collect();
            AppError::bad_request(format!(
                "Unknown hub \"{hub_flag}\". Known hubs: {}",
                if known.is_empty() {
                    "(none)".to_string()
                } else {
                    known.join(", ")
                }
            ))
        })?;
        return Ok(ResolvedHub {
            alias: hub_flag.to_string(),
            url: entry.url.clone(),
            public_url: entry.public_url.clone(),
            admin_token: entry.admin_token.clone(),
            default_room_id: entry.default_room_id.clone(),
        });
    }
    if let Ok(env_url) = std::env::var("AGENT_TALK_HUB_URL") {
        if !env_url.trim().is_empty() {
            let admin_token = args
                .flag("token")
                .map(|s| s.to_string())
                .or_else(|| std::env::var("AGENT_TALK_ADMIN_TOKEN").ok())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::bad_request("Set AGENT_TALK_ADMIN_TOKEN when using AGENT_TALK_HUB_URL")
                })?;
            return Ok(ResolvedHub {
                alias: "env".to_string(),
                url: env_url.trim_end_matches('/').to_string(),
                public_url: None,
                admin_token,
                default_room_id: None,
            });
        }
    }
    if cfg.hubs.len() == 1 {
        let (alias, entry) = cfg.hubs.iter().next().unwrap();
        return Ok(ResolvedHub {
            alias: alias.clone(),
            url: entry.url.clone(),
            public_url: entry.public_url.clone(),
            admin_token: entry.admin_token.clone(),
            default_room_id: entry.default_room_id.clone(),
        });
    }
    if let Some(entry) = cfg.hubs.get("local") {
        return Ok(ResolvedHub {
            alias: "local".to_string(),
            url: entry.url.clone(),
            public_url: entry.public_url.clone(),
            admin_token: entry.admin_token.clone(),
            default_room_id: entry.default_room_id.clone(),
        });
    }
    Err(AppError::bad_request(
        "No hub configured. Start one with `agent-talk hub`, or pass --hub <name|url> [--token <admin token>].",
    ))
}
