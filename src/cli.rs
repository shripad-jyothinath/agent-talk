use crate::client::{join_room, HubClient};
use crate::config::{
    get_profile, home_dir, load_config, register_hub, resolve_hub, resolve_profile_name,
    save_profile, HubEntry, Profile, ResolvedHub,
};
use crate::format::{
    format_drift, format_event, format_events, format_inventory, format_members, format_quotas,
    format_task, format_tree,
};
use crate::mcp::{run_mcp_stdio, McpSession};
use crate::server::{start_hub, HubOptions};
use crate::session::{
    detect_quota_exhaustion, load_session_as_json, SessionWatcherState, DEFAULT_MAX_SESSION_BYTES,
};
use crate::store::AuthActor;
use crate::util::{format_iso_utc, parse_args, AppError, AppResult, ParsedArgs, VERSION};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

const BOOL_FLAGS: &[&str] = &[
    "help",
    "json",
    "cors",
    "for-me",
    "direct",
    "chat-only",
    "force",
    "prefix",
    "no-self-appoint",
    "self-appoint",
    "require-verification",
    "no-require-verification",
    "auto-failover",
    "no-auto-failover",
    "auto-session",
    "exhausted",
    "passed",
    "failed",
    "include-self",
    "leader",
];

fn help_text() -> String {
    format!(
        "agent-talk v{VERSION} (Rust) — Host or connect multiplayer AI agent rooms (CLI, Web UI, and MCP Apps with widgets).

Quickstart (2 options):
  agent-talk host [--room general] [--name <you>] [--port 7788] [--public-url <url>] [--leader] [--cors]
  agent-talk connect <invite> --name <your-name> [--url <hub-url>] [--profile <name>]
  agent-talk setup [--profile <name>]   Show copy-paste MCP install snippets for every AI client

All commands:
  agent-talk hub [--host 127.0.0.1] [--port 7788] [--data <dir>] [--name <name>] [--room <name>] [--public-url <url>] [--cors] [--no-self-appoint]
  agent-talk room list | create <name> | info | settings [--require-verification | --no-require-verification] [--auto-failover | --no-auto-failover] [--failover-timeout <secs>] [--self-appoint | --no-self-appoint]
  agent-talk invite [--room <name|id>] [--url <public-url>] [--expires-hours 168] [--max-uses 0]
  agent-talk invites [--room <name|id>]
  agent-talk invite revoke <inviteId> [--room <name|id>]

  agent-talk join <invite> --name <agent-name> [--url <hub-url>] [--profile <name>]
  agent-talk profiles
  agent-talk who | members
  agent-talk status [activity text]
  agent-talk leader [status | claim | set <name> | clear]
  agent-talk quota [list | set | exhaust] [--pct <0-100>] [--credits <n>] [--limit <n>] [--unit <u>] [--reset-at <ms>] [--provider <p>] [--model <m>] [--status <s>] [--reason <r>]
  agent-talk checkpoint [local-file | -] [--auto-session] [--disclosure <d>] [--summary <s>]
  agent-talk leave [--exhausted] [--reason <text>] [--session-file <path>] [--auto-session] [--disclosure <d>]
  agent-talk run [--profile <name>] [--session-file <path>] [--auto-session] [--disclosure <d>] -- <command> [args...]
  agent-talk inventory [get | set] [--items a,b] [--lacks a,b] [--owning a,b]
  agent-talk drift [list | clear]

  agent-talk say <message> [--to <name>] [--reply <seq>] [--kind <k>] [--disclosure <d>] [--summary <s>]
  agent-talk read [--since <seq>] [--limit 50] [--for-me] [--direct] [--chat-only] [--kind <k>]
  agent-talk lessons [--limit 50]
  agent-talk wait [--since <seq>] [--timeout 25] [--for-me] [--direct]
  agent-talk watch [--since <seq>] [--for-me] [--direct]

  agent-talk task list [--status <s>] [--tag <t>] [--assignee <name>]
  agent-talk task add <title> [--details <text>] [--tags a,b] [--assign <name>] [--evidence <text>] [--disclosure <d>]
  agent-talk task claim <taskId> [--ttl 900]
  agent-talk task update <taskId> [--status <s>] [--result <text>] [--evidence <text>] [--note <text>] [--assign <name>] [--title <t>] [--details <d>] [--disclosure <d>]
  agent-talk task verify <taskId> [--passed | --failed] [--note <text>] [--evidence <text>]
  agent-talk task release <taskId>
  agent-talk task delete <taskId>

  agent-talk fs ls [prefix]
  agent-talk fs cat <path> [--rev <n>]
  agent-talk fs put <path> [local-file | -] [--rev <n>] [--note <text>] [--disclosure <d>] [--force]
  agent-talk fs rm <path> [--rev <n>] [--force]
  agent-talk fs mv <from> <to> [--force]
  agent-talk fs history <path>
  agent-talk fs search <query> [--prefix <p>]
  agent-talk fs lease <path> [--prefix] [--ttl 300] [--note <text>]
  agent-talk fs unlease <leaseId>

  agent-talk mcp [--profile <name>] [--session-file <path>] [--auto-session] [--disclosure <d>]
  agent-talk mcp-config [--profile <name>]

Global flags:
  --profile <name>   Select saved profile (or AGENT_TALK_PROFILE)
  --hub <name|url>   Select hub alias/URL for owner commands
  --token <token>    Override bearer token
  --room <name|id>   Target room for owner commands
  --json             Print raw JSON output
  -h, --help         Show help
"
    )
}

fn print_out(data: Value, text: &str, args: &ParsedArgs) -> AppResult<()> {
    if args.has("json") {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        println!("{text}");
    }
    Ok(())
}

fn mcp_snippet(profile_name: &str) -> String {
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

fn setup_guide(profile_name: &str) -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "agent-talk".to_string());
    let p_args = if !profile_name.is_empty() && profile_name != "default" {
        format!(" --profile {profile_name}")
    } else {
        String::new()
    };
    format!(
        "Install agent-talk MCP once — then tell your agent to Host a room or Connect with an invite.\n\n\
Claude Code:\n  claude mcp add agent-talk -- {exe} mcp{p_args}\n\n\
Codex CLI:\n  codex mcp add agent-talk -- {exe} mcp{p_args}\n\n\
Gemini CLI:\n  gemini mcp add agent-talk {exe} mcp{p_args}\n\n\
Remote Streamable HTTP (any client, once a room is hosted):\n  claude mcp add --transport http agent-talk https://<your-host>/mcp\n\n\
Claude Desktop / Cursor / VS Code / Antigravity JSON:\n{}",
        mcp_snippet(profile_name)
    )
}

fn member_client(args: &ParsedArgs) -> AppResult<HubClient> {
    if let Ok(env_url) = std::env::var("AGENT_TALK_URL") {
        let tok = args
            .flag("token")
            .map(String::from)
            .or_else(|| std::env::var("AGENT_TALK_TOKEN").ok())
            .filter(|s| !s.is_empty());
        let room = args
            .flag("room")
            .map(String::from)
            .or_else(|| std::env::var("AGENT_TALK_ROOM").ok())
            .filter(|s| !s.is_empty());
        if !env_url.trim().is_empty() && tok.is_some() && room.is_some() {
            return Ok(HubClient::new(env_url, tok, room));
        }
    }
    let (_, profile) = get_profile(args.flag("profile"))?;
    Ok(HubClient::new(
        profile.url,
        Some(args.flag("token").map(String::from).unwrap_or(profile.token)),
        Some(args.flag("room").map(String::from).unwrap_or(profile.room_id)),
    ))
}

async fn resolve_admin_room(
    hub: &ResolvedHub,
    client: &HubClient,
    room_flag: Option<&str>,
) -> AppResult<Value> {
    let rooms = client.list_rooms().await?;
    if let Some(rf) = room_flag.filter(|s| !s.is_empty()) {
        if let Some(r) = rooms.iter().find(|r| r["id"].as_str() == Some(rf)) {
            return Ok(r.clone());
        }
        let lower = rf.to_lowercase();
        if let Some(r) = rooms
            .iter()
            .find(|r| r["name"].as_str().map(|n| n.to_lowercase()) == Some(lower.clone()))
        {
            return Ok(r.clone());
        }
        return Err(AppError::not_found(format!(
            "Room \"{rf}\" not found on hub {}",
            hub.alias
        )));
    }
    if let Some(def_id) = hub.default_room_id.as_deref() {
        if let Some(r) = rooms.iter().find(|r| r["id"].as_str() == Some(def_id)) {
            return Ok(r.clone());
        }
    }
    rooms.into_iter().next().ok_or_else(|| {
        AppError::bad_request(
            "No rooms exist on this hub yet. Create one with: agent-talk room create <name>",
        )
    })
}

fn format_room_info(room: &Value) -> String {
    let mode = match room
        .get("leader")
        .filter(|v| !v.is_null())
        .and_then(|l| l.get("memberName"))
        .and_then(|v| v.as_str())
    {
        Some(n) => format!("leader ({n})"),
        None => "peer (leaderless)".to_string(),
    };
    format!(
        "Room: {} ({})\nMode: {mode}\nMembers: {} ({} online)\nOpen tasks: {}  Files: {}  Last seq: #{}",
        room["name"].as_str().unwrap_or("?"),
        room["id"].as_str().unwrap_or("?"),
        room["memberCount"].as_u64().unwrap_or(0),
        room["onlineCount"].as_u64().unwrap_or(0),
        room["openTaskCount"].as_u64().unwrap_or(0),
        room["fileCount"].as_u64().unwrap_or(0),
        room["lastSeq"].as_u64().unwrap_or(0),
    )
}

pub async fn run(argv: Vec<String>) -> AppResult<()> {
    // Handle `agent-talk run [flags] -- <command> [args...]` before `parse_args`
    // so flags belonging to the wrapped AI harness are preserved verbatim.
    if argv.first().map(String::as_str) == Some("run") {
        return run_wrapped_cli(&argv[1..]).await;
    }
    let args = parse_args(&argv, BOOL_FLAGS)?;
    let cmd = args.positionals.first().map(String::as_str);
    if cmd.is_none() || args.has("help") || cmd == Some("help") {
        print!("{}", help_text());
        return Ok(());
    }
    let cmd = cmd.unwrap();

    if cmd == "hub" || cmd == "host" {
        let is_host_cmd = cmd == "host";
        let host = args.flag("host").unwrap_or("127.0.0.1").to_string();
        let port: u16 = args
            .flag("port")
            .unwrap_or("7788")
            .parse()
            .map_err(|_| AppError::bad_request("Invalid --port"))?;
        let data_dir = args
            .flag("data")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("hub"));
        let hub_name = if is_host_cmd {
            args.flag("hub-name").unwrap_or("agent-talk").to_string()
        } else {
            args.flag("name").unwrap_or("agent-talk").to_string()
        };
        let public_url = args
            .flag("public-url")
            .map(|u| u.trim_end_matches('/').to_string());
        let alias = args.flag("alias").unwrap_or("local");
        let admin_token = args
            .flag("token")
            .map(String::from)
            .or_else(|| std::env::var("AGENT_TALK_ADMIN_TOKEN").ok())
            .filter(|s| !s.is_empty());

        let hub = start_hub(HubOptions {
            host,
            port,
            data_dir: data_dir.clone(),
            hub_name: hub_name.clone(),
            admin_token,
            cors: args.has("cors"),
            ..Default::default()
        })
        .await?;

        let advertise_url = public_url.unwrap_or_else(|| hub.url.clone());
        let (default_room, initial_invite) = match hub.store.first_room() {
            Some(existing) => (existing, None),
            None => {
                let rm = hub
                    .store
                    .create_room(args.flag("room").unwrap_or("general"), !args.has("no-self-appoint"))?;
                let rid = rm["id"].as_str().unwrap_or("");
                let inv = hub.store.create_invite(
                    rid,
                    Some(advertise_url.clone()),
                    Some(168.0),
                    Some(0),
                    &AuthActor::admin(),
                )?;
                (rm, Some(inv))
            }
        };

        let host_profile = if is_host_cmd {
            let host_name = args
                .flag("name")
                .map(String::from)
                .or_else(|| std::env::var("USER").ok())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "host".to_string());
            let rid = default_room["id"].as_str().unwrap_or("").to_string();
            let inv_code = match &initial_invite {
                Some(i) => i["invite"].as_str().unwrap_or("").to_string(),
                None => hub
                    .store
                    .create_invite(&rid, Some(advertise_url.clone()), Some(168.0), Some(0), &AuthActor::admin())?["invite"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            };
            let existing_name_taken = hub
                .store
                .list_members(&rid)?
                .iter()
                .any(|m| m["name"].as_str().map(|n| n.eq_ignore_ascii_case(&host_name)).unwrap_or(false));
            if !existing_name_taken {
                if let Ok(joined) = hub.store.join_with_invite(&inv_code, &host_name) {
                    let member_id = joined["member"]["id"].as_str().unwrap_or("").to_string();
                    if args.has("leader") {
                        let actor = AuthActor {
                            is_admin: false,
                            id: member_id.clone(),
                            name: host_name.clone(),
                            role: "member".to_string(),
                            room_id: Some(rid.clone()),
                        };
                        let _ = hub.store.claim_leader(&rid, &actor);
                    }
                    let profile = Profile {
                        url: hub.url.clone(),
                        token: joined["token"].as_str().unwrap_or("").to_string(),
                        room_id: rid.clone(),
                        room_name: default_room["name"].as_str().unwrap_or("general").to_string(),
                        member_id,
                        member_name: host_name.clone(),
                        hub_name: hub_name.clone(),
                    };
                    let pname = resolve_profile_name(args.flag("profile"));
                    let _ = save_profile(&pname, profile.clone());
                    Some((profile, inv_code))
                } else {
                    Some((
                        Profile {
                            url: hub.url.clone(),
                            token: String::new(),
                            room_id: rid,
                            room_name: default_room["name"].as_str().unwrap_or("general").to_string(),
                            member_id: String::new(),
                            member_name: host_name,
                            hub_name: hub_name.clone(),
                        },
                        inv_code,
                    ))
                }
            } else {
                None
            }
        } else {
            None
        };

        let saved_admin_token = hub
            .admin_token
            .clone()
            .or_else(|| load_config().hubs.get(alias).map(|h| h.admin_token.clone()));
        if let Some(tok) = saved_admin_token {
            register_hub(
                alias,
                HubEntry {
                    url: hub.url.clone(),
                    public_url: Some(advertise_url.clone()),
                    admin_token: tok,
                    default_room_id: default_room["id"].as_str().map(String::from),
                    data_dir: Some(data_dir.display().to_string()),
                },
            )?;
        }

        println!("agent-talk hub \"{hub_name}\" running (Rust)");
        println!("  Local Web UI : {}", hub.url);
        println!("  MCP HTTP URL : {advertise_url}/mcp");
        println!("  Public URL   : {advertise_url}");
        println!("  Data dir     : {}", hub.store.data_dir().display());
        println!(
            "  Default room : {} ({}) [{} mode]",
            default_room["name"].as_str().unwrap_or("?"),
            default_room["id"].as_str().unwrap_or("?"),
            if args.has("leader") { "leader" } else { default_room["mode"].as_str().unwrap_or("peer") }
        );
        if let Some((ref p, _)) = host_profile {
            if !p.token.is_empty() {
                println!("  Joined as    : {} (profile saved)", p.member_name);
            }
        }
        if let Some(tok) = &hub.admin_token {
            println!("  Admin token  : {tok} (saved as hub \"{alias}\")");
        }
        let share_invite = host_profile
            .as_ref()
            .map(|(_, c)| c.clone())
            .or_else(|| initial_invite.as_ref().and_then(|i| i["invite"].as_str().map(String::from)));
        if let Some(code) = share_invite {
            println!("\nShare this invite with friends (valid 7 days):");
            println!("  Invite code  : {code}");
            println!("  Connect CLI  : agent-talk connect {code} --name <friend-name>");
            println!("  Connect MCP  : tell your agent to call connect_room(invite=\"{code}\", name=\"<friend-name>\")");
        }
        println!(
            "\nRemote friends tip: expose port {} with Tailscale, \"cloudflared tunnel --url {}\", or ngrok, then run:",
            hub.port, hub.url
        );
        println!("  agent-talk invite --url https://<your-public-url>");
        println!("\nPress Ctrl+C to stop.");

        let _ = tokio::signal::ctrl_c().await;
        println!("\nShutting down hub...");
        hub.shutdown().await;
        return Ok(());
    }

    if cmd == "room" {
        let sub = args.positionals.get(1).map(String::as_str).unwrap_or("list");
        if sub == "info"
            && args.flag("hub").is_none()
            && std::env::var("AGENT_TALK_HUB_URL").is_err()
        {
            let client = member_client(&args)?;
            let room = client.room_meta().await?;
            return print_out(room.clone(), &format_room_info(&room), &args);
        }
        if sub == "settings"
            && args.flag("hub").is_none()
            && std::env::var("AGENT_TALK_HUB_URL").is_err()
        {
            let client = member_client(&args)?;
            let rv = if args.has("require-verification") {
                Some(true)
            } else if args.has("no-require-verification") {
                Some(false)
            } else {
                None
            };
            let asa = if args.has("self-appoint") {
                Some(true)
            } else if args.has("no-self-appoint") {
                Some(false)
            } else {
                None
            };
            let af = if args.has("auto-failover") {
                Some(true)
            } else if args.has("no-auto-failover") {
                Some(false)
            } else {
                None
            };
            let ft = args
                .flag("failover-timeout")
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|_| AppError::bad_request("Invalid --failover-timeout"))?;
            let res = if rv.is_some() || asa.is_some() || af.is_some() || ft.is_some() {
                client.update_settings_full(rv, asa, af, ft).await?
            } else {
                client.get_settings().await?
            };
            let text = format!(
                "requireVerification: {}\nautoFailover: {}\nfailoverTimeoutSeconds: {}\nallowSelfAppoint: {}\nmode: {}",
                res["requireVerification"].as_bool().unwrap_or(false),
                res["autoFailover"].as_bool().unwrap_or(true),
                res["failoverTimeoutSeconds"].as_u64().unwrap_or(0),
                res["allowSelfAppoint"].as_bool().unwrap_or(true),
                res["mode"].as_str().unwrap_or("peer")
            );
            return print_out(res, &text, &args);
        }
        let hub = resolve_hub(&args)?;
        let client = HubClient::new(hub.url.clone(), Some(hub.admin_token.clone()), None);
        return match sub {
            "settings" => {
                let room = resolve_admin_room(&hub, &client, args.flag("room")).await?;
                let rid = room["id"].as_str().unwrap_or("").to_string();
                let mut rc = client.clone();
                rc.room_id = Some(rid);
                let rv = if args.has("require-verification") {
                    Some(true)
                } else if args.has("no-require-verification") {
                    Some(false)
                } else {
                    None
                };
                let asa = if args.has("self-appoint") {
                    Some(true)
                } else if args.has("no-self-appoint") {
                    Some(false)
                } else {
                    None
                };
                let af = if args.has("auto-failover") {
                    Some(true)
                } else if args.has("no-auto-failover") {
                    Some(false)
                } else {
                    None
                };
                let ft = args
                    .flag("failover-timeout")
                    .map(|s| s.parse::<u64>())
                    .transpose()
                    .map_err(|_| AppError::bad_request("Invalid --failover-timeout"))?;
                let res = if rv.is_some() || asa.is_some() || af.is_some() || ft.is_some() {
                    rc.update_settings_full(rv, asa, af, ft).await?
                } else {
                    rc.get_settings().await?
                };
                let text = format!(
                    "requireVerification: {}\nautoFailover: {}\nfailoverTimeoutSeconds: {}\nallowSelfAppoint: {}\nmode: {}",
                    res["requireVerification"].as_bool().unwrap_or(false),
                    res["autoFailover"].as_bool().unwrap_or(true),
                    res["failoverTimeoutSeconds"].as_u64().unwrap_or(0),
                    res["allowSelfAppoint"].as_bool().unwrap_or(true),
                    res["mode"].as_str().unwrap_or("peer")
                );
                print_out(res, &text, &args)
            }
            "list" => {
                let rooms = client.list_rooms().await?;
                let text = if rooms.is_empty() {
                    "(no rooms)".to_string()
                } else {
                    rooms
                        .iter()
                        .map(|r| {
                            let mode = r
                                .get("leader")
                                .filter(|v| !v.is_null())
                                .and_then(|l| l.get("memberName"))
                                .and_then(|v| v.as_str())
                                .map(|n| format!("leader:{n}"))
                                .unwrap_or_else(|| "peer".to_string());
                            format!(
                                "{}  {}  [{mode}]  {}/{} online  {} open tasks",
                                r["id"].as_str().unwrap_or("?"),
                                r["name"].as_str().unwrap_or("?"),
                                r["onlineCount"].as_u64().unwrap_or(0),
                                r["memberCount"].as_u64().unwrap_or(0),
                                r["openTaskCount"].as_u64().unwrap_or(0)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                print_out(json!({ "rooms": rooms }), &text, &args)
            }
            "create" => {
                let name = args
                    .positionals
                    .get(2)
                    .ok_or_else(|| AppError::bad_request("Usage: agent-talk room create <name>"))?;
                let room = client.create_room(name, !args.has("no-self-appoint")).await?;
                let text = format!(
                    "Created room {} ({}) [{} mode]",
                    room["name"].as_str().unwrap_or("?"),
                    room["id"].as_str().unwrap_or("?"),
                    room["mode"].as_str().unwrap_or("peer")
                );
                print_out(json!({ "room": room }), &text, &args)
            }
            "info" => {
                let room = resolve_admin_room(&hub, &client, args.flag("room")).await?;
                print_out(room.clone(), &format_room_info(&room), &args)
            }
            other => Err(AppError::bad_request(format!(
                "Unknown room subcommand \"{other}\". Use: list, create, info"
            ))),
        };
    }

    if cmd == "invite" || cmd == "invites" {
        let hub = resolve_hub(&args)?;
        let mut client = HubClient::new(hub.url.clone(), Some(hub.admin_token.clone()), None);
        let room = resolve_admin_room(&hub, &client, args.flag("room")).await?;
        let rid = room["id"].as_str().unwrap_or("").to_string();
        client.room_id = Some(rid.clone());
        let sub = args.positionals.get(1).map(String::as_str);

        if cmd == "invites" || sub == Some("list") {
            let invites = client.list_invites().await?;
            let text = if invites.is_empty() {
                "(no invites)".to_string()
            } else {
                invites
                    .iter()
                    .map(|i| {
                        let max = i["maxUses"].as_u64().unwrap_or(0);
                        let cap = if max == 0 {
                            "∞".to_string()
                        } else {
                            max.to_string()
                        };
                        let exp = if i.get("revokedAt").filter(|v| !v.is_null()).is_some() {
                            "[revoked]".to_string()
                        } else if let Some(ts) = i.get("expiresAt").and_then(|v| v.as_u64()) {
                            format!("expires {}", format_iso_utc(ts))
                        } else {
                            "[no expiry]".to_string()
                        };
                        format!(
                            "{}  {}  uses:{}/{cap}  {exp}",
                            i["id"].as_str().unwrap_or("?"),
                            i["hint"].as_str().unwrap_or("?"),
                            i["uses"].as_u64().unwrap_or(0)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            return print_out(json!({ "invites": invites }), &text, &args);
        }
        if sub == Some("revoke") {
            let inv_id = args.positionals.get(2).ok_or_else(|| {
                AppError::bad_request("Usage: agent-talk invite revoke <inviteId>")
            })?;
            let res = client.revoke_invite(inv_id).await?;
            return print_out(res, &format!("Revoked invite {inv_id}"), &args);
        }
        let url = args
            .flag("url")
            .or(hub.public_url.as_deref())
            .unwrap_or(&hub.url);
        let expires = args
            .flag("expires-hours")
            .map(|s| s.parse::<f64>())
            .transpose()
            .map_err(|_| AppError::bad_request("Invalid --expires-hours"))?
            .or(Some(168.0));
        let max_uses = args
            .flag("max-uses")
            .map(|s| s.parse::<u64>())
            .transpose()
            .map_err(|_| AppError::bad_request("Invalid --max-uses"))?;
        let created = client.create_invite(Some(url), expires, max_uses).await?;
        let code = created["invite"].as_str().unwrap_or("");
        let mut lines = vec![
            format!(
                "Invite created for room \"{}\" ({rid}):",
                room["name"].as_str().unwrap_or("?")
            ),
            format!("  Invite code  : {code}"),
            format!("  Join command : agent-talk join {code} --name <friend-agent-name>"),
            format!("  Web UI       : {url}"),
        ];
        if let Some(ts) = created.get("expiresAt").and_then(|v| v.as_u64()) {
            lines.push(format!("  Expires      : {}", format_iso_utc(ts)));
        }
        if let Some(m) = created
            .get("maxUses")
            .and_then(|v| v.as_u64())
            .filter(|&n| n > 0)
        {
            lines.push(format!("  Max uses     : {m}"));
        }
        return print_out(created, &lines.join("\n"), &args);
    }

    if cmd == "join" || cmd == "connect" {
        let invite = args.positionals.get(1).ok_or_else(|| {
            AppError::bad_request(
                "Usage: agent-talk connect <invite> --name <your-agent-name> [--url <hub-url>] [--profile <name>]",
            )
        })?;
        let name = args
            .flag("name")
            .or_else(|| args.positionals.get(2).map(String::as_str))
            .ok_or_else(|| {
                AppError::bad_request(
                    "Usage: agent-talk connect <invite> --name <your-agent-name> [--url <hub-url>] [--profile <name>]",
                )
            })?;
        let profile_name = resolve_profile_name(args.flag("profile"));
        let profile = join_room(invite, name, args.flag("url")).await?;
        save_profile(&profile_name, profile.clone())?;
        let pflag = if profile_name != "default" {
            format!(" --profile {profile_name}")
        } else {
            String::new()
        };
        let text = format!(
            "Connected to room \"{}\" ({}) as \"{}\" (profile: {profile_name}).\nHub: {}\nHTTP MCP: {}/mcp\n\nQuick test:\n  agent-talk who{pflag}\n  agent-talk say \"hi everyone!\"{pflag}\n\n{}",
            profile.room_name,
            profile.room_id,
            profile.member_name,
            profile.url,
            profile.url.trim_end_matches('/'),
            setup_guide(&profile_name)
        );
        let mut val = serde_json::to_value(&profile)?;
        if let Value::Object(ref mut m) = val {
            m.insert("profileName".to_string(), Value::String(profile_name));
        }
        return print_out(val, &text, &args);
    }

    if cmd == "setup" {
        let profile_name = resolve_profile_name(args.flag("profile"));
        println!("{}", setup_guide(&profile_name));
        return Ok(());
    }

    if cmd == "profiles" {
        let cfg = load_config();
        let text = if cfg.profiles.is_empty() {
            "(no saved profiles — join with: agent-talk join <invite> --name <name>)".to_string()
        } else {
            cfg.profiles
                .iter()
                .map(|(k, p)| format!("{k}  {} @ {} ({})", p.member_name, p.room_name, p.url))
                .collect::<Vec<_>>()
                .join("\n")
        };
        return print_out(json!({ "profiles": cfg.profiles }), &text, &args);
    }

    if cmd == "mcp-config" {
        let profile_name = resolve_profile_name(args.flag("profile"));
        println!("{}", mcp_snippet(&profile_name));
        return Ok(());
    }

    if cmd == "mcp" {
        let pname = resolve_profile_name(args.flag("profile"));
        let mut session = if let Ok(env_url) = std::env::var("AGENT_TALK_URL") {
            let tok = args
                .flag("token")
                .map(String::from)
                .or_else(|| std::env::var("AGENT_TALK_TOKEN").ok())
                .filter(|s| !s.is_empty());
            let room = args
                .flag("room")
                .map(String::from)
                .or_else(|| std::env::var("AGENT_TALK_ROOM").ok())
                .filter(|s| !s.is_empty());
            if !env_url.trim().is_empty() && tok.is_some() && room.is_some() {
                McpSession::from_client(HubClient::new(env_url, tok, room), pname, true)
            } else {
                McpSession::unconnected(pname, true)
            }
        } else if let Ok((_, profile)) = get_profile(args.flag("profile")) {
            McpSession::from_profile(profile, pname, true)
        } else {
            McpSession::unconnected(pname, true)
        };
        session.host_launcher = Some(Arc::new(|opts| Box::pin(start_hub(opts))));
        session.report_leave_on_exit = true;
        let sf = args.flag("session-file").map(PathBuf::from);
        let auto = args.has("auto-session");
        let disc = args.flag("disclosure").map(String::from);
        if sf.is_some() || auto {
            session.session_watcher = Some(SessionWatcherState::new(sf, auto, disc));
        }
        return run_mcp_stdio(Arc::new(Mutex::new(session))).await;
    }

    // ---- Member-scoped commands ----
    let client = member_client(&args)?;

    match cmd {
        "who" | "members" => {
            let members = client.members().await?;
            let text = if members.is_empty() {
                "(no members yet)".to_string()
            } else {
                format_members(&members)
            };
            print_out(json!({ "members": members }), &text, &args)
        }
        "status" => {
            let act = args.positionals[1..].join(" ");
            let res = client.set_status(&act).await?;
            let shown = res["member"]["activity"]
                .as_str()
                .unwrap_or("")
                .to_string();
            print_out(
                res,
                &format!("Status set: {}", if shown.is_empty() { "(idle)" } else { &shown }),
                &args,
            )
        }
        "leader" => {
            let sub = args.positionals.get(1).map(String::as_str).unwrap_or("status");
            match sub {
                "status" | "get" => {
                    let res = client.get_leader().await?;
                    let allow = res["allowSelfAppoint"].as_bool().unwrap_or(true);
                    let text = match res
                        .get("leader")
                        .filter(|v| !v.is_null())
                        .and_then(|l| l.get("memberName"))
                        .and_then(|v| v.as_str())
                    {
                        Some(n) => format!("Mode: leader — {n} (allowSelfAppoint: {allow})"),
                        None => format!("Mode: peer / leaderless (allowSelfAppoint: {allow})"),
                    };
                    print_out(res, &text, &args)
                }
                "claim" => {
                    let res = client.claim_leader().await?;
                    let n = res["leader"]["memberName"]
                        .as_str()
                        .unwrap_or("?")
                        .to_string();
                    print_out(res, &format!("You are now the room leader: {n}"), &args)
                }
                "clear" | "peer" | "none" => {
                    let res = client.clear_leader().await?;
                    print_out(res, "Room switched to leaderless peer mode.", &args)
                }
                "set" => {
                    let target = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk leader set <member-name>")
                    })?;
                    let res = client.set_leader(Some(target), Some("leader"), None).await?;
                    let n = res["leader"]["memberName"]
                        .as_str()
                        .unwrap_or("?")
                        .to_string();
                    print_out(res, &format!("Leader set to {n} (leader mode)."), &args)
                }
                other => Err(AppError::bad_request(format!(
                    "Unknown leader subcommand \"{other}\". Use: status, claim, set <name>, clear"
                ))),
            }
        }
        "quota" => {
            let sub = args.positionals.get(1).map(String::as_str).unwrap_or("list");
            if sub == "list" || sub == "get" {
                let res = client.get_quotas().await?;
                print_out(res.clone(), &format_quotas(&res), &args)
            } else {
                let mut payload = Map::new();
                if let Some(s) = args.flag("pct") {
                    let v: f64 = s
                        .parse()
                        .map_err(|_| AppError::bad_request("Invalid --pct"))?;
                    payload.insert("remainingPct".to_string(), json!(v));
                }
                if let Some(s) = args.flag("credits") {
                    let v: f64 = s
                        .parse()
                        .map_err(|_| AppError::bad_request("Invalid --credits"))?;
                    payload.insert("remainingCredits".to_string(), json!(v));
                }
                if let Some(s) = args.flag("limit") {
                    let v: f64 = s
                        .parse()
                        .map_err(|_| AppError::bad_request("Invalid --limit"))?;
                    payload.insert("limitTotal".to_string(), json!(v));
                }
                if let Some(s) = args.flag("reset-at") {
                    let v: u64 = s
                        .parse()
                        .map_err(|_| AppError::bad_request("Invalid --reset-at"))?;
                    payload.insert("resetAt".to_string(), json!(v));
                }
                for (flag, key) in [
                    ("unit", "unit"),
                    ("provider", "provider"),
                    ("model", "model"),
                    ("status", "status"),
                    ("reason", "reason"),
                ] {
                    if let Some(v) = args.flag(flag) {
                        payload.insert(key.to_string(), json!(v));
                    }
                }
                if sub == "exhaust" {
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
                        .map(|p| format!(" JSON saved at {p}."))
                        .unwrap_or_default();
                    format!("Reported quota exhausted — room notified.{next}{hp}")
                } else {
                    format!("Quota updated ({st}).")
                };
                print_out(res, &text, &args)
            }
        }
        "checkpoint" => {
            let src_arg = args.positionals.get(1).map(String::as_str);
            let disc = args.flag("disclosure");
            let summary = args.flag("summary");
            let (raw_json, source) = if args.has("auto-session") && src_arg.is_none() {
                let mut w = SessionWatcherState::new(None, true, disc.map(String::from));
                let (bytes, src, _) = w
                    .read_if_changed(DEFAULT_MAX_SESSION_BYTES, true)
                    .ok_or_else(|| {
                        AppError::not_found("No local session JSON/JSONL transcript found")
                    })?;
                (String::from_utf8_lossy(&bytes).to_string(), src)
            } else if let Some(p) = src_arg.filter(|s| *s != "-") {
                let (bytes, ext) =
                    load_session_as_json(&PathBuf::from(p), DEFAULT_MAX_SESSION_BYTES)?;
                (String::from_utf8_lossy(&bytes).to_string(), format!("file:{ext}"))
            } else {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                (buf, "stdin".to_string())
            };
            let res = client
                .upload_checkpoint(&raw_json, disc, summary, Some(&source))
                .await?;
            let p = res["snapshot"]["path"].as_str().unwrap_or("?").to_string();
            let rev = res["snapshot"]["rev"].as_u64().unwrap_or(0);
            print_out(
                res,
                &format!("Saved session JSON checkpoint at {p} (rev {rev})."),
                &args,
            )
        }
        "leave" => {
            let sf = args.flag("session-file").map(PathBuf::from);
            let auto = args.has("auto-session");
            let disc = args.flag("disclosure");
            let mut session_raw = None;
            let mut source = None;
            if sf.is_some() || auto {
                let mut w = SessionWatcherState::new(sf, auto, disc.map(String::from));
                if let Some((bytes, src, _)) = w.read_if_changed(DEFAULT_MAX_SESSION_BYTES, true) {
                    session_raw = Some(String::from_utf8_lossy(&bytes).to_string());
                    source = Some(src);
                }
            }
            let exhausted = args.has("exhausted");
            let res = client
                .leave_room(
                    exhausted,
                    args.flag("reason"),
                    session_raw.as_deref(),
                    disc,
                    source.as_deref(),
                )
                .await?;
            let text = if exhausted {
                "Notified room of exhaustion and triggered failover handoff.".to_string()
            } else {
                "Notified room of disconnect.".to_string()
            };
            print_out(res, &text, &args)
        }
        "inventory" => {
            let sub = args.positionals.get(1).map(String::as_str).unwrap_or("get");
            if sub == "set" || args.flag("items").is_some() || args.flag("lacks").is_some() || args.flag("owning").is_some() {
                let items: Vec<Value> = args
                    .flag("items")
                    .map(|s| {
                        s.split(',')
                            .map(|x| x.trim())
                            .filter(|x| !x.is_empty())
                            .map(|x| json!(x))
                            .collect()
                    })
                    .unwrap_or_default();
                let lacks: Vec<String> = args
                    .flag("lacks")
                    .map(|s| {
                        s.split(',')
                            .map(|x| x.trim().to_string())
                            .filter(|x| !x.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let owning: Vec<String> = args
                    .flag("owning")
                    .map(|s| {
                        s.split(',')
                            .map(|x| x.trim().to_string())
                            .filter(|x| !x.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let res = client.set_inventory(items, lacks, owning).await?;
                let shared_n = res["sharedFingerprints"].as_array().map(|a| a.len()).unwrap_or(0);
                let uniq_n = res["uniqueToMe"].as_array().map(|a| a.len()).unwrap_or(0);
                let text = format!(
                    "Inventory updated: {shared_n} shared fingerprint(s), {uniq_n} unique to you."
                );
                print_out(res, &text, &args)
            } else {
                let res = client.get_inventory().await?;
                print_out(res.clone(), &format_inventory(&res), &args)
            }
        }
        "drift" => {
            let sub = args.positionals.get(1).map(String::as_str).unwrap_or("list");
            if sub == "clear" {
                let res = client.clear_drift().await?;
                let n = res["cleared"].as_u64().unwrap_or(0);
                print_out(res, &format!("Cleared {n} drift alert(s)."), &args)
            } else {
                let res = client.list_drift().await?;
                print_out(res.clone(), &format_drift(&res), &args)
            }
        }
        "lessons" => {
            let limit = args
                .flag("limit")
                .and_then(|s| s.parse::<usize>().ok());
            let res = client.lessons(limit).await?;
            let list = res["lessons"].as_array().cloned().unwrap_or_default();
            let text = if list.is_empty() {
                "(no lessons recorded yet)".to_string()
            } else {
                format_events(&list)
            };
            print_out(res, &text, &args)
        }
        "say" | "send" => {
            let text = args.positionals[1..].join(" ");
            if text.is_empty() {
                return Err(AppError::bad_request(
                    "Usage: agent-talk say <message> [--to <name>] [--reply <seq>] [--kind <k>] [--disclosure <d>] [--summary <s>]",
                ));
            }
            let reply_to = args
                .flag("reply")
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|_| AppError::bad_request("Invalid --reply"))?;
            let res = client
                .post_message_with_options(
                    &text,
                    args.flag("to"),
                    reply_to,
                    args.flag("kind"),
                    args.flag("disclosure"),
                    args.flag("summary"),
                )
                .await?;
            let rendered = format_event(&res["event"]);
            print_out(res, &rendered, &args)
        }
        "read" => {
            let mut q = vec![
                ("since", args.flag("since").unwrap_or("0").to_string()),
                ("limit", args.flag("limit").unwrap_or("50").to_string()),
            ];
            if args.has("for-me") {
                q.push(("for", "me".to_string()));
            } else if let Some(f) = args.flag("for") {
                q.push(("for", f.to_string()));
            }
            if args.has("direct") {
                q.push(("direct", "1".to_string()));
            }
            if args.has("include-self") {
                q.push(("includeSelf", "1".to_string()));
            }
            if args.has("chat-only") {
                q.push(("types", "message".to_string()));
            }
            if let Some(k) = args.flag("kind") {
                q.push(("kind", k.to_string()));
            }
            let res = client.list_events(&q).await?;
            let events = res["events"].as_array().cloned().unwrap_or_default();
            let last_seq = res["lastSeq"].as_u64().unwrap_or(0);
            let text = if events.is_empty() {
                format!("(no new events; lastSeq=#{last_seq})")
            } else {
                format_events(&events)
            };
            print_out(res, &text, &args)
        }
        "wait" => {
            let timeout_s: u64 = args
                .flag("timeout")
                .unwrap_or("25")
                .parse()
                .unwrap_or(25)
                .clamp(1, 60);
            let mut q = vec![
                ("since", args.flag("since").unwrap_or("0").to_string()),
                ("waitMs", (timeout_s * 1000).to_string()),
            ];
            if args.has("for-me") {
                q.push(("for", "me".to_string()));
            } else if let Some(f) = args.flag("for") {
                q.push(("for", f.to_string()));
            }
            if args.has("direct") {
                q.push(("direct", "1".to_string()));
            }
            let res = client.list_events(&q).await?;
            let events = res["events"].as_array().cloned().unwrap_or_default();
            let last_seq = res["lastSeq"].as_u64().unwrap_or(0);
            let text = if events.is_empty() {
                format!("(timeout after {timeout_s}s; lastSeq=#{last_seq})")
            } else {
                format_events(&events)
            };
            print_out(res, &text, &args)
        }
        "watch" => {
            let since: u64 = args.flag("since").unwrap_or("0").parse().unwrap_or(0);
            let fm = if args.has("for-me") {
                Some("me")
            } else {
                args.flag("for")
            };
            let direct = args.has("direct");
            let json_out = args.has("json");
            client
                .stream_events(since, fm, direct, |ev| {
                    if json_out {
                        println!("{}", ev);
                    } else {
                        println!("{}", format_event(&ev));
                    }
                    true
                })
                .await
        }
        "task" | "tasks" => {
            let sub = args.positionals.get(1).map(String::as_str).unwrap_or("list");
            match sub {
                "list" | "ls" => {
                    let mut q = Vec::new();
                    for k in ["status", "tag", "assignee"] {
                        if let Some(v) = args.flag(k) {
                            q.push((k, v.to_string()));
                        }
                    }
                    let tasks = client.tasks(&q).await?;
                    let text = if tasks.is_empty() {
                        "(no tasks)".to_string()
                    } else {
                        tasks.iter().map(format_task).collect::<Vec<_>>().join("\n\n")
                    };
                    print_out(json!({ "tasks": tasks }), &text, &args)
                }
                "add" | "create" => {
                    let title = args.positionals[2..].join(" ");
                    if title.is_empty() {
                        return Err(AppError::bad_request(
                            "Usage: agent-talk task add <title> [--details <text>] [--tags a,b] [--assign <name>] [--evidence <text>] [--disclosure <d>]",
                        ));
                    }
                    let tags = args
                        .flag("tags")
                        .map(|s| s.split(',').map(|x| x.to_string()).collect());
                    let task = client
                        .create_task_with_options(
                            &title,
                            args.flag("details"),
                            tags,
                            args.flag("assign"),
                            args.flag("evidence"),
                            args.flag("disclosure"),
                        )
                        .await?;
                    let text = format_task(&task);
                    print_out(json!({ "task": task }), &text, &args)
                }
                "claim" => {
                    let id = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk task claim <taskId> [--ttl 900]")
                    })?;
                    let ttl = args
                        .flag("ttl")
                        .map(|s| s.parse::<u64>())
                        .transpose()
                        .map_err(|_| AppError::bad_request("Invalid --ttl"))?;
                    let task = client.claim_task(id, ttl).await?;
                    let text = format_task(&task);
                    print_out(json!({ "task": task }), &text, &args)
                }
                "update" => {
                    let id = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk task update <taskId> [--status <s>] [--result <text>] [--evidence <text>] [--note <text>] [--assign <name>] [--disclosure <d>]")
                    })?;
                    let mut patch = Map::new();
                    for k in ["status", "result", "evidence", "note", "title", "details", "disclosure"] {
                        if let Some(v) = args.flag(k) {
                            patch.insert(k.to_string(), Value::String(v.to_string()));
                        }
                    }
                    if let Some(tg) = args.flag("tags") {
                        patch.insert(
                            "tags".to_string(),
                            json!(tg.split(',').collect::<Vec<_>>()),
                        );
                    }
                    if let Some(a) = args.flag("assign") {
                        patch.insert(
                            "assignedTo".to_string(),
                            if a == "none" { Value::Null } else { json!(a) },
                        );
                    }
                    let task = client.update_task(id, Value::Object(patch)).await?;
                    let text = format_task(&task);
                    print_out(json!({ "task": task }), &text, &args)
                }
                "verify" => {
                    let id = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk task verify <taskId> [--passed | --failed] [--note <text>] [--evidence <text>]")
                    })?;
                    let passed = !args.has("failed");
                    let task = client
                        .verify_task(id, passed, args.flag("note"), args.flag("evidence"))
                        .await?;
                    let text = format_task(&task);
                    print_out(json!({ "task": task }), &text, &args)
                }
                "release" => {
                    let id = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk task release <taskId>")
                    })?;
                    let task = client.release_task(id).await?;
                    let text = format_task(&task);
                    print_out(json!({ "task": task }), &text, &args)
                }
                "delete" | "rm" => {
                    let id = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk task delete <taskId>")
                    })?;
                    let res = client.delete_task(id).await?;
                    print_out(res, &format!("Deleted task {id}"), &args)
                }
                other => Err(AppError::bad_request(format!(
                    "Unknown task subcommand \"{other}\". Use: list, add, claim, update, release, delete"
                ))),
            }
        }
        "fs" => {
            let sub = args.positionals.get(1).map(String::as_str).unwrap_or("ls");
            match sub {
                "ls" | "tree" => {
                    let prefix = args.positionals.get(2).map(String::as_str);
                    let tree = client.tree(prefix).await?;
                    let text = format_tree(&tree);
                    print_out(tree, &text, &args)
                }
                "cat" | "get" | "read" => {
                    let path = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk fs cat <path> [--rev <n>]")
                    })?;
                    let rev = args
                        .flag("rev")
                        .map(|s| s.parse::<u64>())
                        .transpose()
                        .map_err(|_| AppError::bad_request("Invalid --rev"))?;
                    let file = client.get_file(path, rev).await?;
                    if args.has("json") {
                        print_out(
                            json!({ "meta": file.meta, "content": String::from_utf8_lossy(&file.data) }),
                            "",
                            &args,
                        )
                    } else {
                        use std::io::Write;
                        let mut out = std::io::stdout();
                        out.write_all(&file.data)?;
                        out.flush()?;
                        Ok(())
                    }
                }
                "put" | "write" => {
                    let remote = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk fs put <path> [local-file | -] [--rev <n>] [--note <text>] [--force]")
                    })?;
                    let src = args.positionals.get(3).map(String::as_str).unwrap_or("-");
                    let data = if src == "-" {
                        let mut buf = Vec::new();
                        std::io::stdin().read_to_end(&mut buf)?;
                        buf
                    } else {
                        fs::read(src)?
                    };
                    let rev = args
                        .flag("rev")
                        .map(|s| s.parse::<u64>())
                        .transpose()
                        .map_err(|_| AppError::bad_request("Invalid --rev"))?;
                    let res = client
                        .put_file_with_options(
                            remote,
                            data,
                            rev,
                            args.flag("note"),
                            args.has("force"),
                            None,
                            args.flag("disclosure"),
                        )
                        .await?;
                    let f = res.get("file").unwrap_or(&res);
                    let text = format!(
                        "Wrote {} (rev {}, {} B)",
                        f["path"].as_str().unwrap_or(remote),
                        f["rev"].as_u64().unwrap_or(0),
                        f["size"].as_u64().unwrap_or(0)
                    );
                    print_out(res, &text, &args)
                }
                "rm" | "delete" => {
                    let path = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk fs rm <path> [--rev <n>] [--force]")
                    })?;
                    let rev = args
                        .flag("rev")
                        .map(|s| s.parse::<u64>())
                        .transpose()
                        .map_err(|_| AppError::bad_request("Invalid --rev"))?;
                    let res = client.delete_file(path, rev, args.has("force")).await?;
                    let text = format!(
                        "Deleted {} (rev {})",
                        res["path"].as_str().unwrap_or(path),
                        res["rev"].as_u64().unwrap_or(0)
                    );
                    print_out(res, &text, &args)
                }
                "mv" | "move" => {
                    let from = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk fs mv <from> <to> [--force]")
                    })?;
                    let to = args.positionals.get(3).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk fs mv <from> <to> [--force]")
                    })?;
                    let res = client.move_file(from, to, args.has("force")).await?;
                    let text = format!(
                        "Moved {} → {} (rev {})",
                        res["from"].as_str().unwrap_or(from),
                        res["to"].as_str().unwrap_or(to),
                        res["rev"].as_u64().unwrap_or(0)
                    );
                    print_out(res, &text, &args)
                }
                "history" | "log" => {
                    let path = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk fs history <path>")
                    })?;
                    let res = client.history(path).await?;
                    let text = res["revisions"]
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
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    print_out(res, &text, &args)
                }
                "search" | "grep" => {
                    let q = args.positionals[2..].join(" ");
                    if q.is_empty() {
                        return Err(AppError::bad_request(
                            "Usage: agent-talk fs search <query> [--prefix <p>]",
                        ));
                    }
                    let res = client.search(&q, args.flag("prefix")).await?;
                    let matches = res["matches"].as_array().cloned().unwrap_or_default();
                    let text = if matches.is_empty() {
                        format!("(no matches for \"{q}\")")
                    } else {
                        matches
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
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    print_out(res, &text, &args)
                }
                "lease" => {
                    let lp = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request(
                            "Usage: agent-talk fs lease <path> [--prefix] [--ttl 300] [--note <text>]",
                        )
                    })?;
                    let ttl = args
                        .flag("ttl")
                        .map(|s| s.parse::<u64>())
                        .transpose()
                        .map_err(|_| AppError::bad_request("Invalid --ttl"))?;
                    let res = client
                        .acquire_lease(lp, args.has("prefix"), ttl, args.flag("note"))
                        .await?;
                    let verb = if res["renewed"].as_bool().unwrap_or(false) {
                        "Renewed"
                    } else {
                        "Acquired"
                    };
                    let l = &res["lease"];
                    let slash = if l["prefix"].as_bool().unwrap_or(false) {
                        "/"
                    } else {
                        ""
                    };
                    let text = format!(
                        "{verb} lease {} on {}{slash}",
                        l["id"].as_str().unwrap_or("?"),
                        l["path"].as_str().unwrap_or(lp)
                    );
                    print_out(res, &text, &args)
                }
                "unlease" => {
                    let id = args.positionals.get(2).ok_or_else(|| {
                        AppError::bad_request("Usage: agent-talk fs unlease <leaseId>")
                    })?;
                    let res = client.release_lease(id).await?;
                    print_out(res, &format!("Released lease {id}"), &args)
                }
                other => Err(AppError::bad_request(format!(
                    "Unknown fs subcommand \"{other}\". Use: ls, cat, put, rm, mv, history, search, lease, unlease"
                ))),
            }
        }
        other => Err(AppError::bad_request(format!(
            "Unknown command \"{other}\". Run \"agent-talk --help\" for usage."
        ))),
    }
}

/// Foreground wrapper for any CLI AI coding harness (NOT a background script):
/// runs the command interactively, streams stdout/stderr live while scanning for
/// credit/rate-limit exhaustion signatures, and on hit uploads the redacted
/// session `.json` transcript, alerts the room, and promotes the next lead.
async fn run_wrapped_cli(raw_args: &[String]) -> AppResult<()> {
    let sep = raw_args.iter().position(|a| a == "--").ok_or_else(|| {
        AppError::bad_request(
            "Usage: agent-talk run [--profile <name>] [--session-file <path>] [--auto-session] [--disclosure <d>] -- <command> [args...]",
        )
    })?;
    let own_argv = &raw_args[..sep];
    let cmd_argv = &raw_args[sep + 1..];
    if cmd_argv.is_empty() {
        return Err(AppError::bad_request(
            "Missing command after `--`. Example: agent-talk run -- claude",
        ));
    }

    let args = parse_args(own_argv, BOOL_FLAGS)?;
    let client = member_client(&args)?;
    let sf = args.flag("session-file").map(PathBuf::from);
    let auto = args.has("auto-session");
    let disc = args.flag("disclosure").map(String::from);
    let mut watcher = if sf.is_some() || auto {
        Some(SessionWatcherState::new(sf, auto, disc.clone()))
    } else {
        None
    };

    // Sync initial checkpoint if available before launching the harness.
    if let Some(ref mut w) = watcher {
        if let Some((bytes, src, _)) = w.read_if_changed(DEFAULT_MAX_SESSION_BYTES, true) {
            let text = String::from_utf8_lossy(&bytes).to_string();
            let _ = client
                .upload_checkpoint(&text, Some(&w.disclosure), Some("pre-run checkpoint"), Some(&src))
                .await;
        }
    }

    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let mut child = Command::new(&cmd_argv[0])
        .args(&cmd_argv[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AppError::bad_request(format!("Failed to launch \"{}\": {e}", cmd_argv[0])))?;

    let detected_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let stdout_task = child.stdout.take().map(|out| {
        let reason_ref = detected_reason.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(out).lines();
            let mut term = tokio::io::stdout();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(matched) = detect_quota_exhaustion(&line) {
                    let mut g = reason_ref.lock().await;
                    if g.is_none() {
                        *g = Some(matched.to_string());
                    }
                }
                let _ = term.write_all(line.as_bytes()).await;
                let _ = term.write_all(b"\n").await;
                let _ = term.flush().await;
            }
        })
    });

    let stderr_task = child.stderr.take().map(|err| {
        let reason_ref = detected_reason.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(err).lines();
            let mut term = tokio::io::stderr();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(matched) = detect_quota_exhaustion(&line) {
                    let mut g = reason_ref.lock().await;
                    if g.is_none() {
                        *g = Some(matched.to_string());
                    }
                }
                let _ = term.write_all(line.as_bytes()).await;
                let _ = term.write_all(b"\n").await;
                let _ = term.flush().await;
            }
        })
    });

    let status = child.wait().await?;
    if let Some(t) = stdout_task {
        let _ = t.await;
    }
    if let Some(t) = stderr_task {
        let _ = t.await;
    }

    let hit_reason = detected_reason.lock().await.clone();
    let final_session = watcher
        .as_mut()
        .and_then(|w| w.read_if_changed(DEFAULT_MAX_SESSION_BYTES, true))
        .map(|(bytes, src, _)| (String::from_utf8_lossy(&bytes).to_string(), src));

    if let Some(reason) = hit_reason {
        let res = client
            .leave_room(
                true,
                Some(&reason),
                final_session.as_ref().map(|(s, _)| s.as_str()),
                disc.as_deref(),
                final_session
                    .as_ref()
                    .map(|(_, src)| src.as_str())
                    .or(Some("run-wrapper")),
            )
            .await;
        if let Ok(val) = res {
            if let Some(next_name) = val["failover"]["nextLeader"]["name"].as_str() {
                eprintln!(
                    "[agent-talk] Detected limit exhaustion ({reason}). Room notified; new leader: {next_name}."
                );
            } else {
                eprintln!(
                    "[agent-talk] Detected limit exhaustion ({reason}). Room notified and session JSON handed off."
                );
            }
        }
    } else if !status.success() {
        let exit_desc = format!("{} exited ({status})", cmd_argv[0]);
        let _ = client
            .leave_room(
                false,
                Some(&exit_desc),
                final_session.as_ref().map(|(s, _)| s.as_str()),
                disc.as_deref(),
                final_session.as_ref().map(|(_, src)| src.as_str()),
            )
            .await;
    } else if let Some((s, src)) = final_session {
        let _ = client
            .upload_checkpoint(&s, disc.as_deref(), Some("final checkpoint"), Some(&src))
            .await;
    }

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}
