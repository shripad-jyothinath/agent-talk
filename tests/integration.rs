use agent_talk::client::{join_room, HubClient};
use agent_talk::mcp::{run_mcp_io, McpSession};
use agent_talk::server::{start_hub, HubHandle, HubOptions};
use agent_talk::util::random_id;
use agent_talk::widgets;
use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// RAII temp directory so directories are always removed, even if an assertion panics.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("agent-talk-rs-{label}-{}", random_id("", 6)));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RoomFixture {
    _dir: TempDir,
    hub: HubHandle,
    admin: HubClient,
    admin_token: String,
    room_id: String,
    invite: String,
    alice: HubClient,
    bob: HubClient,
    carol: HubClient,
    alice_token: String,
}

async fn setup_room_with_opts(
    max_uses: Option<u64>,
    allow_self_appoint: bool,
    max_file_bytes: Option<usize>,
) -> RoomFixture {
    let dir = TempDir::new("fx");
    let mut opts = HubOptions {
        host: "127.0.0.1".to_string(),
        port: 0,
        data_dir: dir.path().clone(),
        hub_name: "test-hub".to_string(),
        ..Default::default()
    };
    if let Some(m) = max_file_bytes {
        opts.max_file_bytes = m;
    }
    let hub = start_hub(opts).await.unwrap();
    let admin_token = hub.admin_token.clone().unwrap();
    let mut admin = HubClient::new(hub.url.clone(), Some(admin_token.clone()), None);
    let room = admin.create_room("squad", allow_self_appoint).await.unwrap();
    let room_id = room["id"].as_str().unwrap().to_string();
    admin.room_id = Some(room_id.clone());
    let inv = admin
        .create_invite(Some(&hub.url), Some(1.0), max_uses)
        .await
        .unwrap();
    let invite = inv["invite"].as_str().unwrap().to_string();

    let alice_p = join_room(&invite, "alice", None).await.unwrap();
    let bob_p = join_room(&invite, "bob", None).await.unwrap();
    let carol_p = join_room(&invite, "carol", None).await.unwrap();

    let alice = HubClient::new(alice_p.url, Some(alice_p.token.clone()), Some(room_id.clone()));
    let bob = HubClient::new(bob_p.url, Some(bob_p.token), Some(room_id.clone()));
    let carol = HubClient::new(carol_p.url, Some(carol_p.token), Some(room_id.clone()));

    RoomFixture {
        _dir: dir,
        hub,
        admin,
        admin_token,
        room_id,
        invite,
        alice,
        bob,
        carol,
        alice_token: alice_p.token,
    }
}

async fn setup_room(max_uses: Option<u64>, allow_self_appoint: bool) -> RoomFixture {
    setup_room_with_opts(max_uses, allow_self_appoint, None).await
}

#[tokio::test]
async fn multi_friend_chat_dm_mentions_unicode_and_invite_guards() {
    let fx = setup_room(Some(3), true).await;

    let err = join_room(&fx.invite, "dave", None).await.unwrap_err();
    assert_eq!(err.status, 401);
    assert!(err.message.contains("maximum"));

    let inv2 = fx.admin.create_invite(Some(&fx.hub.url), None, None).await.unwrap();
    let inv2_code = inv2["invite"].as_str().unwrap();
    let dup = join_room(inv2_code, "ALICE", None).await.unwrap_err();
    assert_eq!(dup.status, 409);

    // Unicode/emoji boundary next to @mention must not panic and must resolve cleanly.
    let m1 = fx
        .alice
        .post_message("🚀 Hey @bob, can you take the API? 日本語 @carol", None, None)
        .await
        .unwrap();
    let mentions = m1["event"]["mentions"].as_array().unwrap();
    assert_eq!(mentions.len(), 2);
    assert_eq!(mentions[0]["name"], "bob");
    assert_eq!(mentions[1]["name"], "carol");

    let m2 = fx
        .alice
        .post_message("Secret note for carol", Some("carol"), None)
        .await
        .unwrap();
    assert_eq!(m2["event"]["to"]["name"], "carol");

    // Bob sees broadcast mentioning him, NOT carol's DM, and NOT his own messages.
    let bob_inbox = fx.bob.list_messages(&[("for", "me".into())]).await.unwrap();
    let bob_msgs = bob_inbox["messages"].as_array().unwrap();
    assert_eq!(bob_msgs.len(), 1);
    assert!(bob_msgs[0]["text"].as_str().unwrap().contains("@bob"));

    // Carol direct filter sees the mention AND her DM.
    let carol_dm = fx
        .carol
        .list_messages(&[("for", "me".into()), ("direct", "1".into())])
        .await
        .unwrap();
    let carol_msgs = carol_dm["messages"].as_array().unwrap();
    assert_eq!(carol_msgs.len(), 2);
    assert!(carol_msgs.iter().any(|m| m["text"] == "Secret note for carol"));

    // Revoked invite fails.
    fx.admin.revoke_invite(inv2["id"].as_str().unwrap()).await.unwrap();
    let rev_err = join_room(inv2_code, "dave", None).await.unwrap_err();
    assert_eq!(rev_err.status, 401);

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn security_cross_room_isolation_auth_and_limits() {
    let fx = setup_room_with_opts(None, false, Some(64)).await;
    let http = Client::new();

    // Missing & bad bearer tokens -> 401
    assert_eq!(http.get(format!("{}/api/me", fx.hub.url)).send().await.unwrap().status(), 401);
    assert_eq!(
        http.get(format!("{}/api/me", fx.hub.url))
            .header("Authorization", "Bearer bad_token")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // Malformed JSON -> 400
    assert_eq!(
        http.post(format!("{}/api/join", fx.hub.url))
            .header("Content-Type", "application/json")
            .body("{not-json")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    // Member cannot create rooms or invites -> 403
    assert_eq!(fx.alice.create_room("hacked", true).await.unwrap_err().status, 403);
    assert_eq!(fx.alice.create_invite(None, None, None).await.unwrap_err().status, 403);

    // Cross-room isolation: Alice's room A token cannot touch room B
    let room_b = fx.admin.create_room("secret-room", true).await.unwrap();
    let room_b_id = room_b["id"].as_str().unwrap();
    let alice_in_b = HubClient::new(
        fx.hub.url.clone(),
        Some(fx.alice_token.clone()),
        Some(room_b_id.to_string()),
    );
    assert_eq!(alice_in_b.room_meta().await.unwrap_err().status, 403);
    assert_eq!(alice_in_b.list_messages(&[]).await.unwrap_err().status, 403);
    assert_eq!(alice_in_b.post_message("intrude", None, None).await.unwrap_err().status, 403);

    // allow_self_appoint=false blocks self-claim (403) while admin can still appoint
    assert_eq!(fx.alice.claim_leader().await.unwrap_err().status, 403);
    let appointed = fx.admin.set_leader(Some("alice"), Some("leader"), None).await.unwrap();
    assert_eq!(appointed["leader"]["memberName"], "alice");

    // Task delete: random peer (bob) cannot delete alice's task; creator/leader can
    let t = fx.bob.create_task("Bob task", None, None, None).await.unwrap();
    let tid = t["id"].as_str().unwrap();
    assert_eq!(fx.carol.delete_task(tid).await.unwrap_err().status, 403);
    fx.alice.delete_task(tid).await.unwrap(); // alice is leader

    // Oversized file upload rejected (413)
    let too_big = vec![b'a'; 128];
    assert_eq!(
        fx.alice.put_file("big.txt", too_big, None, None, false, None).await.unwrap_err().status,
        413
    );

    // Admin calling /messages?for=me should succeed (not 404 resolving "admin")
    assert!(fx.admin.list_messages(&[("for", "me".into())]).await.is_ok());

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn leaderless_peer_vs_optional_leader_mode() {
    let fx = setup_room(None, true).await;

    let init = fx.alice.get_leader().await.unwrap();
    assert_eq!(init["mode"], "peer");
    assert!(init["leader"].is_null());

    let claimed = fx.alice.claim_leader().await.unwrap();
    assert_eq!(claimed["mode"], "leader");
    assert_eq!(claimed["leader"]["memberName"], "alice");

    assert_eq!(fx.bob.claim_leader().await.unwrap_err().status, 409);
    assert_eq!(fx.bob.clear_leader().await.unwrap_err().status, 403);

    let task = fx.alice.create_task("Build auth", None, None, Some("bob")).await.unwrap();
    assert_eq!(task["assignedTo"]["name"], "bob");
    assert_eq!(
        fx.carol
            .update_task(task["id"].as_str().unwrap(), json!({ "assignedTo": "carol" }))
            .await
            .unwrap_err()
            .status,
        403
    );

    let handed = fx.alice.set_leader(Some("bob"), Some("leader"), None).await.unwrap();
    assert_eq!(handed["leader"]["memberName"], "bob");

    let cleared = fx.bob.clear_leader().await.unwrap();
    assert_eq!(cleared["mode"], "peer");
    assert!(cleared["leader"].is_null());

    let members = fx.alice.members().await.unwrap();
    assert!(members.iter().all(|m| !m["isLeader"].as_bool().unwrap_or(false)));

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn parallel_claims_workspace_occ_stale_deps_and_leases() {
    let fx = setup_room(None, true).await;

    let t = fx
        .alice
        .create_task("Implement parser", Some("fast"), Some(vec!["backend".into()]), None)
        .await
        .unwrap();
    let tid = t["id"].as_str().unwrap().to_string();

    let (r1, r2, r3) = tokio::join!(
        fx.alice.claim_task(&tid, Some(60)),
        fx.bob.claim_task(&tid, Some(60)),
        fx.carol.claim_task(&tid, Some(60))
    );
    let results = [r1, r2, r3];
    let wins: Vec<_> = results.iter().filter(|r| r.is_ok()).collect();
    assert_eq!(wins.len(), 1);
    let winner_name = wins[0].as_ref().unwrap()["claim"]["memberName"]
        .as_str()
        .unwrap();
    let (winner, loser) = match winner_name {
        "alice" => (&fx.alice, &fx.bob),
        "bob" => (&fx.bob, &fx.alice),
        _ => (&fx.carol, &fx.alice),
    };

    assert_eq!(
        loser.update_task(&tid, json!({ "status": "done" })).await.unwrap_err().status,
        409
    );
    let done = winner
        .update_task(&tid, json!({ "status": "done", "result": "Parser tests pass" }))
        .await
        .unwrap();
    assert_eq!(done["status"], "done");
    assert!(done["claim"].is_null());

    // OCC + STORM rich conflict response
    let w1 = fx
        .alice
        .put_file("src/app.rs", b"fn v() -> u8 { 1 }\n".to_vec(), Some(0), Some("init"), false, None)
        .await
        .unwrap();
    assert_eq!(w1["rev"], 1);
    fx.bob
        .put_file("src/app.rs", b"fn v() -> u8 { 2 }\n".to_vec(), Some(1), Some("bump"), false, None)
        .await
        .unwrap();
    let conflict = fx
        .alice
        .put_file("src/app.rs", b"fn v() -> u8 { 9 }\n".to_vec(), Some(1), Some("stale"), false, None)
        .await
        .unwrap_err();
    assert_eq!(conflict.status, 409);
    assert_eq!(conflict.extra["currentRev"], 2);
    assert_eq!(conflict.extra["latestContent"], "fn v() -> u8 { 2 }\n");

    // Stale dependency check
    fx.carol
        .put_file("src/types.rs", b"type T = u8;\n".to_vec(), Some(0), None, false, None)
        .await
        .unwrap();
    fx.carol
        .put_file("src/types.rs", b"type T = u16;\n".to_vec(), Some(1), None, false, None)
        .await
        .unwrap();
    let deps = json!({ "src/types.rs": 1 });
    let dep_err = fx
        .alice
        .put_file("src/use.rs", b"// uses T\n".to_vec(), Some(0), None, false, Some(&deps))
        .await
        .unwrap_err();
    assert_eq!(dep_err.status, 409);
    assert_eq!(dep_err.extra["staleDependencies"][0]["currentRev"], 2);

    // Prefix lease blocks child files & overlapping sub-prefixes; same owner renews
    let lease = fx.alice.acquire_lease("src/api/", true, Some(60), Some("refactor")).await.unwrap();
    assert_eq!(lease["lease"]["path"], "src/api");
    assert_eq!(lease["renewed"], false);
    let renewed = fx.alice.acquire_lease("src/api", true, Some(120), Some("still going")).await.unwrap();
    assert_eq!(renewed["renewed"], true);
    assert_eq!(
        fx.bob.acquire_lease("src/api/v2", true, Some(60), None).await.unwrap_err().status,
        409
    );
    assert_eq!(
        fx.bob.acquire_lease("src/api/routes.rs", false, Some(60), None).await.unwrap_err().status,
        409
    );
    assert_eq!(
        fx.bob.put_file("src/api/routes.rs", b"nope".to_vec(), None, None, false, None).await.unwrap_err().status,
        409
    );
    fx.alice.put_file("src/api/routes.rs", b"ok\n".to_vec(), Some(0), None, false, None).await.unwrap();
    fx.alice.release_lease(lease["lease"]["id"].as_str().unwrap()).await.unwrap();
    fx.bob
        .put_file("src/api/routes.rs", b"updated by bob\n".to_vec(), Some(1), None, false, None)
        .await
        .unwrap();

    // Search, history, move, delete, path traversal
    let search = fx.alice.search("updated by bob", None).await.unwrap();
    assert_eq!(search["matches"].as_array().unwrap().len(), 1);
    let hist = fx.alice.history("src/app.rs").await.unwrap();
    assert_eq!(hist["revisions"].as_array().unwrap().len(), 2);
    let moved = fx.bob.move_file("src/api/routes.rs", "src/routes.rs", false).await.unwrap();
    assert_eq!(moved["to"], "src/routes.rs");
    fx.bob.delete_file("src/routes.rs", None, false).await.unwrap();
    assert_eq!(
        fx.alice.put_file("../escape.txt", b"bad".to_vec(), None, None, false, None).await.unwrap_err().status,
        400
    );

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn ttl_expiry_and_binary_workspace_files() {
    let fx = setup_room(None, true).await;

    // Binary file containing NUL byte round-trips intact and is skipped by search
    let bin_bytes: Vec<u8> = vec![0x89, 0x50, 0x4e, 0x47, 0x00, 0x01, 0x02, 0xff];
    fx.alice
        .put_file("assets/logo.bin", bin_bytes.clone(), Some(0), Some("bin"), false, None)
        .await
        .unwrap();
    let got = fx.bob.get_file("assets/logo.bin", None).await.unwrap();
    assert_eq!(got.data, bin_bytes);
    let srch = fx.bob.search("PNG", None).await.unwrap();
    assert!(srch["matches"].as_array().unwrap().is_empty());

    // MCP workspace_read reports binary metadata instead of corrupted UTF-8
    let sess = Arc::new(Mutex::new(McpSession::from_client(
        fx.bob.clone(),
        "test".to_string(),
        false,
    )));
    let mcp_bin = agent_talk::mcp::call_tool(
        &sess,
        "workspace_read",
        &json!({ "path": "assets/logo.bin" }),
    )
    .await
    .unwrap();
    assert_eq!(mcp_bin["structuredContent"]["binary"], true);

    // 1-second task claim & file lease both expire cleanly
    let t = fx.alice.create_task("Short task", None, None, None).await.unwrap();
    let tid = t["id"].as_str().unwrap();
    fx.alice.claim_task(tid, Some(1)).await.unwrap();
    fx.alice.acquire_lease("shared.txt", false, Some(1), None).await.unwrap();
    assert_eq!(fx.bob.claim_task(tid, Some(60)).await.unwrap_err().status, 409);
    assert_eq!(
        fx.bob.put_file("shared.txt", b"wait".to_vec(), None, None, false, None).await.unwrap_err().status,
        409
    );

    tokio::time::sleep(Duration::from_millis(1150)).await;
    let reclaimed = fx.bob.claim_task(tid, Some(60)).await.unwrap();
    assert_eq!(reclaimed["claim"]["memberName"], "bob");
    let wrote = fx.bob.put_file("shared.txt", b"now unlocked\n".to_vec(), Some(0), None, false, None).await.unwrap();
    assert_eq!(wrote["rev"], 1);

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn long_poll_sse_persistence_and_web_ui() {
    let fx = setup_room(None, true).await;

    let html = reqwest::get(format!("{}/", fx.hub.url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("agent-talk"));
    assert!(html.contains("Leaderless"));
    assert!(!html.contains(".innerHTML"));

    let base = fx.bob.list_events(&[]).await.unwrap()["lastSeq"].as_u64().unwrap();
    let alice_clone = fx.alice.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = alice_clone.post_message("ping bob!", None, None).await;
    });
    let woke = fx
        .bob
        .list_events(&[
            ("since", base.to_string()),
            ("for", "me".into()),
            ("waitMs", "5000".into()),
        ])
        .await
        .unwrap();
    assert!(woke["events"].as_array().unwrap().iter().any(|e| e["text"] == "ping bob!"));

    let sse_since = woke["lastSeq"].as_u64().unwrap();
    let alice_sse = fx.alice.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = alice_sse.post_message("sse hello", None, None).await;
    });
    let mut got_sse = None;
    fx.carol
        .stream_events(sse_since, None, false, |ev| {
            got_sse = Some(ev);
            false
        })
        .await
        .unwrap();
    assert_eq!(got_sse.unwrap()["text"], "sse hello");

    // Persistence across restart (reusing same data dir)
    let dir_path = fx._dir.path().clone();
    let room_id = fx.room_id.clone();
    let alice_tok = fx.alice_token.clone();
    let admin_tok = fx.admin_token.clone();
    fx.hub.shutdown().await;

    let hub2 = start_hub(HubOptions {
        host: "127.0.0.1".to_string(),
        port: 0,
        data_dir: dir_path,
        hub_name: "test-hub".to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    let alice2 = HubClient::new(hub2.url.clone(), Some(alice_tok), Some(room_id.clone()));
    let msgs = alice2.list_messages(&[]).await.unwrap();
    assert!(msgs["messages"].as_array().unwrap().iter().any(|m| m["text"] == "sse hello"));
    let admin2 = HubClient::new(hub2.url.clone(), Some(admin_tok), None);
    assert_eq!(admin2.list_rooms().await.unwrap()[0]["id"], room_id);

    hub2.shutdown().await;
}

#[tokio::test]
async fn mcp_apps_widgets_resources_prompts_and_structured_output() {
    let fx = setup_room(None, true).await;
    let mut s = McpSession::from_client(fx.alice.clone(), "test".to_string(), true);
    s.persist_profile = false;
    let session = Arc::new(Mutex::new(s));

    let reqs = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-11-25" } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/read", "params": { "uri": widgets::URI_LAUNCHER } }),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/read", "params": { "uri": "agent-talk://room/status" } }),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "prompts/list" }),
        json!({ "jsonrpc": "2.0", "id": 7, "method": "prompts/get", "params": { "name": "parallel_team_protocol" } }),
        json!({ "jsonrpc": "2.0", "id": 8, "method": "logging/setLevel", "params": { "level": "debug" } }),
        json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": "room_status", "arguments": {} } }),
        json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": { "name": "room_leader", "arguments": { "action": "claim" } } }),
        json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": { "name": "workspace_write", "arguments": { "path": "plan.md", "content": "# Plan v1\n", "ifMatchRev": 0, "note": "draft" } } }),
        json!({ "jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": { "name": "workspace_write", "arguments": { "path": "plan.md", "content": "# Plan stale\n", "ifMatchRev": 0, "note": "stale" } } }),
        json!({ "jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": { "name": "room_send", "arguments": { "text": "plan ready @bob" } } }),
    ]
    .iter()
    .map(|v| format!("{v}\n"))
    .collect::<String>();

    let input = Cursor::new(reqs.into_bytes());
    let mut output = Vec::new();
    run_mcp_io(session, input, &mut output).await.unwrap();
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let by_id = |id: u64| lines.iter().find(|l| l["id"].as_u64() == Some(id)).unwrap();

    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(
        by_id(1)["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/ui"]["mimeTypes"][0],
        widgets::MIME_MCP_APP
    );

    let tools = by_id(2)["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 32);
    for t in tools {
        assert!(t["title"].is_string(), "missing title on {}", t["name"]);
        assert_eq!(t["outputSchema"]["type"], "object", "missing outputSchema on {}", t["name"]);
        assert!(t["annotations"].is_object(), "missing annotations on {}", t["name"]);
        assert!(
            t["_meta"]["ui"]["resourceUri"].as_str().unwrap_or("").starts_with("ui://"),
            "missing _meta.ui.resourceUri on {}",
            t["name"]
        );
    }

    let resources = by_id(3)["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 8);
    let ui_content = &by_id(4)["result"]["contents"][0];
    assert_eq!(ui_content["mimeType"], widgets::MIME_MCP_APP);
    assert!(ui_content["text"].as_str().unwrap().contains("ui/initialize"));
    assert!(ui_content["text"].as_str().unwrap().contains("2026-01-26"));
    assert!(ui_content["_meta"]["ui"]["csp"]["connectDomains"].is_array());
    assert_eq!(by_id(5)["result"]["contents"][0]["mimeType"], "application/json");

    assert_eq!(by_id(6)["result"]["prompts"].as_array().unwrap().len(), 4);
    assert!(by_id(7)["result"]["messages"][0]["content"]["text"].as_str().unwrap().contains("host_room"));
    assert!(by_id(8)["result"].is_object());

    assert!(by_id(9)["result"]["structuredContent"]["room"].is_object());
    assert!(by_id(9)["result"]["content"][0]["text"].as_str().unwrap().contains("peer (leaderless)"));
    assert!(by_id(10)["result"]["content"][0]["text"].as_str().unwrap().contains("current leader is alice"));
    assert_eq!(by_id(11)["result"]["structuredContent"]["rev"], 1);
    // STORM conflict surfaces latestContent directly inside MCP error response
    assert_eq!(by_id(12)["result"]["isError"], true);
    assert!(by_id(12)["result"]["content"][0]["text"].as_str().unwrap().contains("# Plan v1"));
    assert!(by_id(13)["result"]["content"][0]["text"].as_str().unwrap().contains("Sent #"));

    fx.hub.shutdown().await;
}

#[test]
fn embedded_widget_and_ui_js_syntax_and_safety() {
    let node_ok = Command::new("node").arg("-v").output().is_ok();
    for (uri, script) in widgets::all_widget_scripts_for_test() {
        assert!(!script.contains(".innerHTML"), "unsafe innerHTML found in {uri}");
        if node_ok {
            let mut child = Command::new("node")
                .args(["-e", "const fs=require('fs'); new Function(fs.readFileSync(0,'utf8'));"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.as_mut().unwrap().write_all(script.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "JS syntax error in {uri}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    // Also check standalone Web UI HTML script
    let ui_html = include_str!("../src/ui.html");
    assert!(!ui_html.contains(".innerHTML"), "unsafe innerHTML found in ui.html");
    if node_ok {
        let start = ui_html.find("<script>").unwrap() + "<script>".len();
        let end = ui_html.rfind("</script>").unwrap();
        let script = &ui_html[start..end];
        let mut child = Command::new("node")
            .args(["-e", "const fs=require('fs'); new Function(fs.readFileSync(0,'utf8'));"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(script.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "JS syntax error in ui.html: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn mcp_host_and_connect_two_agents() {
    let dir_host = TempDir::new("mcp-host");
    let mut host_s = McpSession::unconnected("host".to_string(), true);
    host_s.persist_profile = false;
    host_s.data_dir = Some(dir_host.path().clone());
    host_s.host_launcher = Some(Arc::new(|opts| Box::pin(start_hub(opts))));
    let host_session = Arc::new(Mutex::new(host_s));

    let host_res = agent_talk::mcp::call_tool(
        &host_session,
        "host_room",
        &json!({ "roomName": "hackathon", "name": "maya", "leaderMode": false }),
    )
    .await
    .unwrap();
    let invite = host_res["structuredContent"]["invite"].as_str().unwrap().to_string();
    assert_eq!(host_res["structuredContent"]["mode"], "peer");
    assert!(invite.starts_with("at1_"));

    let mut friend_s = McpSession::unconnected("friend".to_string(), true);
    friend_s.persist_profile = false;
    let friend_session = Arc::new(Mutex::new(friend_s));
    let conn_res = agent_talk::mcp::call_tool(
        &friend_session,
        "connect_room",
        &json!({ "invite": invite, "name": "ravi" }),
    )
    .await
    .unwrap();
    assert_eq!(conn_res["structuredContent"]["roomName"], "hackathon");

    agent_talk::mcp::call_tool(
        &host_session,
        "room_send",
        &json!({ "text": "welcome @ravi — grab frontend!" }),
    )
    .await
    .unwrap();
    let read_res = agent_talk::mcp::call_tool(
        &friend_session,
        "room_read",
        &json!({ "forMe": true }),
    )
    .await
    .unwrap();
    assert!(read_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("welcome @ravi"));

    let embedded = host_session.lock().await.embedded_hub.take();
    if let Some(h) = embedded {
        h.shutdown().await;
    }
}

#[tokio::test]
async fn mcp_streamable_http_endpoint() {
    let fx = setup_room(None, true).await;
    let http = Client::new();
    let mcp_url = format!("{}/mcp", fx.hub.url);

    // Malformed JSON -> 400
    assert_eq!(
        http.post(&mcp_url)
            .header("Content-Type", "application/json")
            .body("{bad")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    // initialize returns Mcp-Session-Id
    let init_res = http
        .post(&mcp_url)
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-11-25" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_res.status(), 200);
    let sid = init_res
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Notification returns 202 Accepted
    let notif = http
        .post(&mcp_url)
        .header("Mcp-Session-Id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .unwrap();
    assert_eq!(notif.status(), 202);

    // resources/read returns ui:// widget over Streamable HTTP
    let ui_res = http
        .post(&mcp_url)
        .header("Mcp-Session-Id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "id": 10, "method": "resources/read", "params": { "uri": widgets::URI_DASHBOARD } }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(ui_res["result"]["contents"][0]["mimeType"], widgets::MIME_MCP_APP);

    // Unauthenticated room_status rejected
    let unauth = http
        .post(&mcp_url)
        .header("Mcp-Session-Id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "room_status", "arguments": {} } }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(unauth["result"]["isError"], true);

    // Remote host_room forbidden
    let remote_host = http
        .post(&mcp_url)
        .header("Mcp-Session-Id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "host_room", "arguments": {} } }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(remote_host["result"]["isError"], true);

    // connect_room binds session so subsequent room_send works
    let conn = http
        .post(&mcp_url)
        .header("Mcp-Session-Id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "connect_room", "arguments": { "invite": fx.invite, "name": "http-bot" } } }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(conn["result"]["structuredContent"]["connected"], true);

    let sent = http
        .post(&mcp_url)
        .header("Mcp-Session-Id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "room_send", "arguments": { "text": "hi from http mcp" } } }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(sent["result"]["content"][0]["text"].as_str().unwrap().contains("Sent #"));

    // Passing Bearer token directly on a fresh session also authenticates
    let bearer_res = http
        .post(&mcp_url)
        .header("Authorization", format!("Bearer {}", fx.alice_token))
        .json(&json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "room_members", "arguments": {} } }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(bearer_res["result"]["structuredContent"]["members"].as_array().unwrap().len() >= 4);

    // GET -> 405, DELETE -> 204
    assert_eq!(http.get(&mcp_url).send().await.unwrap().status(), 405);
    assert_eq!(
        http.delete(&mcp_url)
            .header("Mcp-Session-Id", &sid)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    fx.hub.shutdown().await;
}

#[test]
fn mcp_binary_stdio_host_without_prior_config() {
    let home = TempDir::new("mcp-bin-home");
    let bin = env!("CARGO_BIN_EXE_agent-talk");
    let mut child = Command::new(bin)
        .arg("mcp")
        .env("AGENT_TALK_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send_recv = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let init = send_recv(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-11-25" } }));
    assert_eq!(init["result"]["serverInfo"]["name"], "agent-talk");

    let hosted = send_recv(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "host_room", "arguments": { "roomName": "demo", "name": "solo" } }
    }));
    assert_eq!(hosted["result"]["structuredContent"]["connected"], true);
    assert!(hosted["result"]["structuredContent"]["invite"].as_str().unwrap().starts_with("at1_"));

    let sent = send_recv(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "room_send", "arguments": { "text": "real stdio works" } }
    }));
    assert!(sent["result"]["content"][0]["text"].as_str().unwrap().contains("Sent #"));

    // Close stdin so embedded hub shuts down cleanly and process exits 0
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "mcp binary exited with {status}");
}

#[tokio::test]
async fn cli_smoke_test_two_friends() {
    let fx = setup_room(None, true).await;
    let home_a = TempDir::new("cli-a");
    let home_b = TempDir::new("cli-b");
    let note_file = home_a.path().join("note.txt");
    fs::write(&note_file, "shared notes from erin\n").unwrap();
    let bin = env!("CARGO_BIN_EXE_agent-talk").to_string();
    let inv = fx.invite.clone();
    let ha = home_a.path().clone();
    let hb = home_b.path().clone();

    let run_cli = move |home: PathBuf, args: Vec<String>| {
        let bin = bin.clone();
        tokio::task::spawn_blocking(move || {
            let out = Command::new(&bin)
                .args(&args)
                .env("AGENT_TALK_HOME", &home)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "cli failed ({args:?}): {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        })
    };

    assert!(run_cli(ha.clone(), vec!["connect".into(), inv.clone(), "--name".into(), "erin".into()]).await.unwrap().contains("Connected to room"));
    assert!(run_cli(hb.clone(), vec!["connect".into(), inv, "--name".into(), "frank".into()]).await.unwrap().contains("Connected to room"));
    assert!(run_cli(ha.clone(), vec!["say".into(), "hello from erin".into()]).await.unwrap().contains("hello from erin"));
    assert!(run_cli(hb.clone(), vec!["read".into(), "--chat-only".into()]).await.unwrap().contains("hello from erin"));
    let task_json: Value = serde_json::from_str(
        &run_cli(ha.clone(), vec!["task".into(), "add".into(), "Write docs".into(), "--json".into()]).await.unwrap(),
    )
    .unwrap();
    let tid = task_json["task"]["id"].as_str().unwrap().to_string();
    assert!(run_cli(hb.clone(), vec!["task".into(), "claim".into(), tid.clone()]).await.unwrap().contains("claimed by frank"));
    assert!(run_cli(hb.clone(), vec!["task".into(), "update".into(), tid, "--status".into(), "done".into(), "--result".into(), "docs ready".into()]).await.unwrap().contains("[done]"));
    assert!(run_cli(ha.clone(), vec!["fs".into(), "put".into(), "docs/note.txt".into(), note_file.display().to_string(), "--note".into(), "initial".into()]).await.unwrap().contains("Wrote docs/note.txt"));
    assert!(run_cli(hb.clone(), vec!["fs".into(), "cat".into(), "docs/note.txt".into()]).await.unwrap().contains("shared notes from erin"));
    assert!(run_cli(ha.clone(), vec!["leader".into(), "claim".into()]).await.unwrap().contains("now the room leader: erin"));
    assert!(run_cli(ha.clone(), vec!["leader".into(), "clear".into()]).await.unwrap().contains("leaderless peer mode"));
    assert!(run_cli(ha.clone(), vec!["setup".into()]).await.unwrap().contains("claude mcp add"));
    assert!(run_cli(ha.clone(), vec!["mcp-config".into()]).await.unwrap().contains("mcpServers"));

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn harmony_evidence_gated_verification_and_self_verify_block() {
    let fx = setup_room(None, true).await;

    // Leader/owner enables requireVerification; regular peer in peer mode cannot.
    assert_eq!(
        fx.alice.update_settings(Some(true), None).await.unwrap_err().status,
        403
    );
    let st = fx.admin.update_settings(Some(true), None).await.unwrap();
    assert_eq!(st["requireVerification"], true);

    let t = fx
        .alice
        .create_task("Ship auth middleware", Some("JWT check"), None, None)
        .await
        .unwrap();
    let tid = t["id"].as_str().unwrap();
    fx.bob.claim_task(tid, Some(60)).await.unwrap();

    // Direct done is blocked when requireVerification=true.
    let blocked = fx
        .bob
        .update_task(tid, json!({ "status": "done", "result": "done!" }))
        .await
        .unwrap_err();
    assert_eq!(blocked.status, 409);
    assert!(blocked.message.contains("pending_review"));

    // Submit pending_review with evidence.
    let sub = fx
        .bob
        .update_task(
            tid,
            json!({
                "status": "pending_review",
                "result": "Implemented JWT verify",
                "evidence": "cargo test auth: 14 passed"
            }),
        )
        .await
        .unwrap();
    assert_eq!(sub["status"], "pending_review");
    assert_eq!(sub["submittedBy"]["name"], "bob");
    assert_eq!(sub["evidence"], "cargo test auth: 14 passed");

    // Self-verification is blocked.
    let self_err = fx
        .bob
        .verify_task(tid, true, Some("looks good to me"), None)
        .await
        .unwrap_err();
    assert_eq!(self_err.status, 409);

    // Peer rejection returns task to in_progress (still claimed by bob).
    let rej = fx
        .carol
        .verify_task(tid, false, Some("Missing exp claim check"), None)
        .await
        .unwrap();
    assert_eq!(rej["status"], "in_progress");
    assert_eq!(rej["verification"]["passed"], false);

    // Resubmit & peer approval marks done and clears claim.
    fx.bob
        .update_task(tid, json!({ "status": "pending_review", "evidence": "cargo test auth: 15 passed" }))
        .await
        .unwrap();
    let ok = fx
        .alice
        .verify_task(tid, true, Some("Verified locally"), Some("sha256:abc"))
        .await
        .unwrap();
    assert_eq!(ok["status"], "done");
    assert!(ok["claim"].is_null());
    assert_eq!(ok["verification"]["passed"], true);
    assert_eq!(ok["verification"]["verifiedBy"]["name"], "alice");

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn harmony_message_kinds_lessons_and_inventory_fingerprints() {
    let fx = setup_room(None, true).await;

    // Structured message kinds + invalid kind rejected.
    assert_eq!(
        fx.alice
            .post_message_with_options("bad", None, None, Some("bogus"), None, None)
            .await
            .unwrap_err()
            .status,
        400
    );
    fx.alice
        .post_message_with_options(
            "POST /users returns { id, email }",
            None,
            None,
            Some("contract"),
            None,
            None,
        )
        .await
        .unwrap();
    fx.bob
        .post_message_with_options(
            "Avoid holding std Mutex across .await",
            None,
            None,
            Some("lesson"),
            None,
            None,
        )
        .await
        .unwrap();

    let contracts = fx
        .carol
        .list_messages(&[("kind", "contract".into())])
        .await
        .unwrap();
    assert_eq!(contracts["messages"].as_array().unwrap().len(), 1);
    assert_eq!(contracts["messages"][0]["kind"], "contract");

    let lessons = fx.carol.lessons(Some(20)).await.unwrap();
    assert_eq!(lessons["lessons"].as_array().unwrap().len(), 1);
    assert!(lessons["lessons"][0]["text"].as_str().unwrap().contains("Mutex"));

    // Context-fingerprint back-channel: 8-byte SHA-256 hex (16 chars)
    let inv_a = fx
        .alice
        .set_inventory(
            vec![
                json!({ "label": "api-schema", "text": "GET /items -> Item[]" }),
                json!({ "label": "alice-draft", "text": "internal notes A" }),
            ],
            vec!["db-migrations".into()],
            vec!["api/".into()],
        )
        .await
        .unwrap();
    assert_eq!(
        inv_a["inventory"]["items"][0]["fingerprint"]
            .as_str()
            .unwrap()
            .len(),
        16
    );

    let inv_b = fx
        .bob
        .set_inventory(
            vec![
                json!({ "label": "api-schema-copy", "text": "GET /items -> Item[]" }),
                json!({ "label": "db-migrations", "text": "CREATE TABLE items..." }),
            ],
            vec!["alice-draft".into()],
            vec!["db/".into()],
        )
        .await
        .unwrap();
    let shared = inv_b["sharedFingerprints"].as_array().unwrap();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0]["members"][0], "alice");
    let unique = inv_b["uniqueToMe"].as_array().unwrap();
    assert_eq!(unique.len(), 1);
    assert_eq!(unique[0]["label"], "db-migrations");
    let missing = inv_b["othersMissing"].as_array().unwrap();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0]["member"], "alice");
    assert_eq!(missing[0]["lacks"], "db-migrations");

    let room_inv = fx.carol.get_inventory().await.unwrap();
    assert_eq!(room_inv["inventories"].as_array().unwrap().len(), 2);
    assert_eq!(room_inv["sharedFingerprints"].as_array().unwrap().len(), 1);

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn harmony_drift_detectors_cooldown_and_clear() {
    let fx = setup_room(None, true).await;

    // 1. file_conflict_loop (>= 2 conflicts on same path in 10m)
    fx.alice
        .put_file("shared/config.toml", b"v = 1\n".to_vec(), Some(0), None, false, None)
        .await
        .unwrap();
    assert_eq!(
        fx.bob
            .put_file("shared/config.toml", b"v = 2\n".to_vec(), Some(0), None, false, None)
            .await
            .unwrap_err()
            .status,
        409
    );
    assert!(fx.alice.list_drift().await.unwrap()["alerts"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        fx.bob
            .put_file("shared/config.toml", b"v = 3\n".to_vec(), Some(0), None, false, None)
            .await
            .unwrap_err()
            .status,
        409
    );
    // 3rd conflict on same path hits cooldown — still only 1 alert for that path.
    assert_eq!(
        fx.bob
            .put_file("shared/config.toml", b"v = 4\n".to_vec(), Some(0), None, false, None)
            .await
            .unwrap_err()
            .status,
        409
    );

    // 2. duplicate_task (Jaccard >= 0.6)
    fx.alice
        .create_task("Refactor authentication middleware tokens", None, None, None)
        .await
        .unwrap();
    let dup = fx
        .bob
        .create_task("Refactor authentication middleware", None, None, None)
        .await
        .unwrap();
    assert_eq!(dup["driftAlert"]["kind"], "duplicate_task");

    // 3. message_loop (6 consecutive ping-pong messages with zero progress events)
    for i in 0..3 {
        fx.alice.post_message(&format!("turn a{i}"), None, None).await.unwrap();
        fx.bob.post_message(&format!("turn b{i}"), None, None).await.unwrap();
    }

    let alerts = fx.alice.list_drift().await.unwrap()["alerts"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(alerts.len(), 3);
    assert!(alerts.iter().any(|a| a["kind"] == "file_conflict_loop"));
    assert!(alerts.iter().any(|a| a["kind"] == "duplicate_task"));
    assert!(alerts.iter().any(|a| a["kind"] == "message_loop"));

    // Non-leader cannot clear drift; leader/admin can.
    assert_eq!(fx.bob.clear_drift().await.unwrap_err().status, 403);
    fx.alice.claim_leader().await.unwrap();
    let cleared = fx.alice.clear_drift().await.unwrap();
    assert_eq!(cleared["cleared"], 3);
    assert!(fx.bob.list_drift().await.unwrap()["alerts"]
        .as_array()
        .unwrap()
        .is_empty());

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn harmony_disclosure_enforcement_messages_tasks_and_files() {
    let fx = setup_room(None, true).await;

    // Messages: private hidden from non-actor/non-to; summary-only redacted to summary.
    fx.alice
        .post_message_with_options(
            "TOP SECRET KEY 12345",
            Some("bob"),
            None,
            Some("chat"),
            Some("private"),
            None,
        )
        .await
        .unwrap();
    fx.alice
        .post_message_with_options(
            "RAW STACK TRACE: secret_internal_token",
            None,
            None,
            Some("blocker"),
            Some("summary-only"),
            Some("Auth panic on missing header"),
        )
        .await
        .unwrap();

    // Carol sees neither the private DM nor the raw summary-only text.
    let carol_msgs = fx.carol.list_messages(&[]).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(carol_msgs.len(), 1);
    assert_eq!(carol_msgs[0]["text"], "Auth panic on missing header");
    assert_eq!(carol_msgs[0]["redacted"], true);

    // Bob (DM recipient) DOES see alice's private DM; Alice (author) sees raw summary-only.
    let bob_msgs = fx.bob.list_messages(&[]).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap();
    assert!(bob_msgs.iter().any(|m| m["text"] == "TOP SECRET KEY 12345"));
    let alice_msgs = fx.alice.list_messages(&[]).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap();
    assert!(alice_msgs
        .iter()
        .any(|m| m["text"] == "RAW STACK TRACE: secret_internal_token"));

    // Tasks: private hidden from carol; summary-only hides details/result/evidence.
    let priv_t = fx
        .alice
        .create_task_with_options(
            "Private task",
            Some("secret details"),
            None,
            Some("bob"),
            Some("secret ev"),
            Some("private"),
        )
        .await
        .unwrap();
    let sum_t = fx
        .alice
        .create_task_with_options(
            "Summary task",
            Some("raw sensitive details"),
            None,
            None,
            Some("raw sensitive ev"),
            Some("summary-only"),
        )
        .await
        .unwrap();
    let carol_tasks = fx.carol.tasks(&[]).await.unwrap();
    assert!(!carol_tasks.iter().any(|t| t["id"] == priv_t["id"]));
    let seen_sum = carol_tasks.iter().find(|t| t["id"] == sum_t["id"]).unwrap();
    assert_eq!(seen_sum["details"], "[summary-only]");
    assert!(seen_sum["evidence"].is_null());
    assert_eq!(seen_sum["redacted"], true);
    assert_eq!(fx.bob.tasks(&[]).await.unwrap().iter().filter(|t| t["id"] == priv_t["id"]).count(), 1);
    assert_eq!(
        fx.carol
            .update_task(priv_t["id"].as_str().unwrap(), json!({ "note": "snooping" }))
            .await
            .unwrap_err()
            .status,
        403
    );

    // Workspace files: private hidden in tree/search & 403 on read; summary-only visible in tree but raw read/search blocked.
    fx.alice
        .put_file_with_options(
            "secrets/priv.txt",
            b"PRIVATE_NEEDLE".to_vec(),
            Some(0),
            Some("my secret"),
            false,
            None,
            Some("private"),
        )
        .await
        .unwrap();
    fx.alice
        .put_file_with_options(
            "docs/summary.txt",
            b"SUMMARY_NEEDLE".to_vec(),
            Some(0),
            Some("High-level design note"),
            false,
            None,
            Some("summary-only"),
        )
        .await
        .unwrap();

    let carol_tree = fx.carol.tree(None).await.unwrap();
    let carol_files = carol_tree["files"].as_array().unwrap();
    assert!(!carol_files.iter().any(|f| f["path"] == "secrets/priv.txt"));
    let sum_meta = carol_files.iter().find(|f| f["path"] == "docs/summary.txt").unwrap();
    assert_eq!(sum_meta["note"], "High-level design note");
    assert_eq!(sum_meta["redacted"], true);
    assert_eq!(fx.carol.get_file("secrets/priv.txt", None).await.unwrap_err().status, 403);
    assert_eq!(fx.carol.get_file("docs/summary.txt", None).await.unwrap_err().status, 403);
    assert!(fx.carol.search("NEEDLE", None).await.unwrap()["matches"].as_array().unwrap().is_empty());
    // Author & admin still read raw content.
    assert_eq!(fx.alice.get_file("secrets/priv.txt", None).await.unwrap().data, b"PRIVATE_NEEDLE");
    assert_eq!(fx.admin.get_file("docs/summary.txt", None).await.unwrap().data, b"SUMMARY_NEEDLE");

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn vercel_upstash_redis_rest_sync_and_blobs() {
    use agent_talk::redis_backend::RedisBackend;
    use agent_talk::store::{AuthActor, HubStore};
    use axum::extract::State as AxState;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct MockRedis {
        strings: HashMap<String, String>,
        lists: HashMap<String, Vec<String>>,
    }

    fn exec_cmd(db: &mut MockRedis, cmd: &[Value]) -> Value {
        let op = cmd.first().and_then(|v| v.as_str()).unwrap_or("").to_ascii_uppercase();
        let key = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
        match op.as_str() {
            "GET" => db.strings.get(&key).cloned().map(Value::String).unwrap_or(Value::Null),
            "SET" => {
                let val = cmd.get(2).and_then(|v| v.as_str()).unwrap_or("").to_string();
                db.strings.insert(key, val);
                Value::String("OK".to_string())
            }
            "DEL" => {
                let removed = db.strings.remove(&key).is_some() || db.lists.remove(&key).is_some();
                json!(if removed { 1 } else { 0 })
            }
            "INCR" => {
                let cur = db
                    .strings
                    .get(&key)
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
                    + 1;
                db.strings.insert(key, cur.to_string());
                json!(cur)
            }
            "RPUSH" => {
                let list = db.lists.entry(key).or_default();
                for item in cmd.iter().skip(2) {
                    if let Some(s) = item.as_str() {
                        list.push(s.to_string());
                    }
                }
                json!(list.len())
            }
            "LRANGE" => {
                let items = db.lists.get(&key).cloned().unwrap_or_default();
                Value::Array(items.into_iter().map(Value::String).collect())
            }
            _ => Value::Null,
        }
    }

    async fn handle_cmd(
        AxState(db): AxState<Arc<std::sync::Mutex<MockRedis>>>,
        Json(cmd): Json<Vec<Value>>,
    ) -> Json<Value> {
        let mut g = db.lock().unwrap();
        Json(json!({ "result": exec_cmd(&mut g, &cmd) }))
    }

    async fn handle_pipeline(
        AxState(db): AxState<Arc<std::sync::Mutex<MockRedis>>>,
        Json(cmds): Json<Vec<Vec<Value>>>,
    ) -> Json<Value> {
        let mut g = db.lock().unwrap();
        let res: Vec<Value> = cmds
            .iter()
            .map(|c| json!({ "result": exec_cmd(&mut g, c) }))
            .collect();
        Json(Value::Array(res))
    }

    let db = Arc::new(std::sync::Mutex::new(MockRedis::default()));
    let app = Router::new()
        .route("/", post(handle_cmd))
        .route("/pipeline", post(handle_pipeline))
        .with_state(db);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let redis = Arc::new(RedisBackend::new(
        format!("http://127.0.0.1:{port}"),
        "mock-token",
        "test-prefix",
    ));

    // Instance A creates room, invite, member, message, and binary workspace file, then flushes.
    let dir_a = TempDir::new("redis-a");
    let store_a = HubStore::open_with_redis(
        dir_a.path(),
        "vercel-hub",
        Some("admin_secret_123".to_string()),
        1024 * 1024,
        redis.clone(),
    )
    .await
    .unwrap();
    let rm = store_a.create_room("serverless", true).unwrap();
    let rid = rm["id"].as_str().unwrap().to_string();
    let inv = store_a
        .create_invite(&rid, Some("https://example.vercel.app".to_string()), Some(1.0), None, &AuthActor::admin())
        .unwrap();
    let joined = store_a.join_with_invite(inv["invite"].as_str().unwrap(), "zoe").unwrap();
    let zoe_actor = store_a.authenticate(joined["token"].as_str().unwrap()).unwrap();
    store_a
        .post_message(&rid, &zoe_actor, "hello from instance A", None, None, Some("contract"), None, None)
        .unwrap();
    let payload = vec![0xde, 0xad, 0x00, 0xbe, 0xef];
    let put = store_a
        .put_file(&rid, "bin/data.bin", &payload, &zoe_actor, Some(0), "init blob", false, None, Some("room"))
        .unwrap();
    let sha = put["sha256"].as_str().unwrap().to_string();
    store_a.flush_to_redis(&redis).await.unwrap();

    // Instance B (fresh empty temp dir simulating cold Vercel instance) hydrates from Redis.
    let dir_b = TempDir::new("redis-b");
    let store_b = HubStore::open_with_redis(
        dir_b.path(),
        "vercel-hub",
        Some("admin_secret_123".to_string()),
        1024 * 1024,
        redis.clone(),
    )
    .await
    .unwrap();
    let zoe_b = store_b.authenticate(joined["token"].as_str().unwrap()).unwrap();
    assert_eq!(zoe_b.name, "zoe");
    let msgs = store_b
        .list_messages(
            &rid,
            &agent_talk::store::EventQuery {
                viewer: Some(zoe_b.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(msgs["messages"][0]["text"], "hello from instance A");
    assert_eq!(msgs["messages"][0]["kind"], "contract");

    // Fetch blob lazily from Redis into Instance B's cache and read it intact.
    store_b.ensure_blob(&rid, &sha, &redis).await.unwrap();
    let blob = store_b.get_file(&rid, "bin/data.bin", None, Some(&zoe_b)).unwrap();
    assert_eq!(blob.data, payload);

    srv.abort();
}

#[tokio::test]
async fn credit_failover_promotes_highest_limit_and_sends_full_json_chat() {
    let fx = setup_room(None, true).await;

    // Alice is leader (90%), bob has 35%, carol has 82%.
    fx.alice.claim_leader().await.unwrap();
    fx.alice
        .report_quota(json!({ "remainingPct": 90.0, "provider": "anthropic" }))
        .await
        .unwrap();
    fx.bob
        .report_quota(json!({ "remainingCredits": 350.0, "limitTotal": 1000.0, "unit": "credits" }))
        .await
        .unwrap();
    fx.carol
        .report_quota(json!({ "remainingPct": 82.0, "provider": "openai" }))
        .await
        .unwrap();

    // Preview next leader candidate should be carol (82% > 35%).
    let q_view = fx.bob.get_quotas().await.unwrap();
    assert_eq!(q_view["nextLeaderCandidate"]["name"], "carol");

    // Alice uploads a JSONL session transcript containing secrets that MUST be redacted.
    let raw_jsonl = concat!(
        r#"{"role":"user","content":"Implement auth using sk-ant-abcdefghijklmnop123456"}"#,
        "\n",
        r#"{"role":"assistant","content":"Done! Also checked ghp_1234567890abcdefghijklmnop"}"#,
        "\n"
    );
    let ckpt = fx
        .alice
        .upload_checkpoint(raw_jsonl, Some("room"), Some("before limit"), Some("jsonl"))
        .await
        .unwrap();
    assert_eq!(ckpt["snapshot"]["path"], "handoffs/alice-session.json");

    // Alice sends a private DM to bob that MUST NOT leak into the failover JSON dump.
    fx.alice
        .post_message_with_options("PRIVATE_NOTE_NOT_IN_DUMP", Some("bob"), None, Some("chat"), Some("private"), None)
        .await
        .unwrap();

    // Alice hits low (<=10%) -> warning emitted, still leader.
    let low_res = fx
        .alice
        .report_quota(json!({ "remainingPct": 8.0 }))
        .await
        .unwrap();
    assert_eq!(low_res["quota"]["status"], "low");
    assert_eq!(fx.bob.get_leader().await.unwrap()["leader"]["memberName"], "alice");

    // Alice hits exhausted -> room notified, carol (82%) becomes leader, full redacted JSON sent in chat + workspace!
    let ex_res = fx
        .alice
        .report_quota(json!({ "status": "exhausted", "reason": "HTTP 429 insufficient_quota" }))
        .await
        .unwrap();
    assert_eq!(ex_res["failover"]["triggered"], true);
    assert_eq!(ex_res["failover"]["wasLeader"], true);
    assert_eq!(ex_res["failover"]["nextLeader"]["name"], "carol");
    let handoff_path = ex_res["failover"]["handoffPath"].as_str().unwrap().to_string();

    // Leader is now carol!
    assert_eq!(fx.bob.get_leader().await.unwrap()["leader"]["memberName"], "carol");

    // Full JSON file saved in workspace is valid JSON, contains transcript, redacted secrets, NO private DM.
    let saved_file = fx.carol.get_file(&handoff_path, None).await.unwrap();
    let saved_str = String::from_utf8(saved_file.data).unwrap();
    assert!(saved_str.contains("Implement auth using"));
    assert!(saved_str.contains("[REDACTED]"));
    assert!(!saved_str.contains("sk-ant-abcdefghijklmnop123456"));
    assert!(!saved_str.contains("ghp_1234567890abcdefghijklmnop"));
    assert!(!saved_str.contains("PRIVATE_NOTE_NOT_IN_DUMP"));
    let parsed_bundle: Value = serde_json::from_str(&saved_str).unwrap();
    assert_eq!(parsed_bundle["exhaustedAgent"]["name"], "alice");
    assert_eq!(parsed_bundle["nextLeader"]["name"], "carol");
    assert!(parsed_bundle["sessionTranscript"].is_array());
    assert_eq!(parsed_bundle["sessionTranscript"].as_array().unwrap().len(), 2);

    // Entire .json chat was ALSO sent in the chatroom (mentioning @carol)!
    let carol_msgs = fx.carol.list_messages(&[("limit", "50".into())]).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap();
    let handoff_msg = carol_msgs
        .iter()
        .find(|m| m["text"].as_str().unwrap_or("").contains("[FAILOVER JSON for alice]"))
        .expect("missing inline failover JSON message in chat");
    assert!(handoff_msg["text"].as_str().unwrap().contains("@carol"));
    assert!(handoff_msg["text"].as_str().unwrap().contains("Implement auth using"));
    assert!(!handoff_msg["text"].as_str().unwrap().contains("sk-ant-abcdefghijklmnop123456"));

    // Carol also exhausts -> bob (35%) becomes leader.
    let ex2 = fx
        .carol
        .report_quota(json!({ "remainingPct": 0.0, "reason": "out of credits" }))
        .await
        .unwrap();
    assert_eq!(ex2["failover"]["nextLeader"]["name"], "bob");
    assert_eq!(fx.alice.get_leader().await.unwrap()["leader"]["memberName"], "bob");

    // Bob also exhausts -> no eligible agent left -> falls back cleanly to leaderless peer mode!
    let ex3 = fx
        .bob
        .report_quota(json!({ "remainingCredits": 0.0 }))
        .await
        .unwrap();
    assert!(ex3["failover"]["nextLeader"].is_null());
    assert_eq!(fx.alice.get_leader().await.unwrap()["mode"], "peer");

    // Alice recovers credits -> status back to ok and room notified.
    let rec = fx
        .alice
        .report_quota(json!({ "remainingPct": 100.0, "status": "ok" }))
        .await
        .unwrap();
    assert_eq!(rec["quota"]["status"], "ok");

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn credit_failover_chunked_json_and_private_disclosure() {
    let fx = setup_room(None, true).await;
    fx.alice.claim_leader().await.unwrap();
    fx.bob.report_quota(json!({ "remainingPct": 70.0 })).await.unwrap();

    // 1. Multi-chunk (>24 KB) JSON chat sent across multiple numbered handoff messages without losing bytes.
    let big_items: Vec<Value> = (0..120)
        .map(|i| json!({ "idx": i, "msg": format!("🚀 step {i} {}", "x".repeat(240)) }))
        .collect();
    let big_json = serde_json::to_string(&big_items).unwrap();
    assert!(big_json.len() > 28_000 && big_json.len() < 120_000);
    fx.alice
        .upload_checkpoint(&big_json, Some("room"), Some("large transcript"), Some("json"))
        .await
        .unwrap();
    let res = fx
        .alice
        .report_quota(json!({ "status": "exhausted", "reason": "limit hit" }))
        .await
        .unwrap();
    assert_eq!(res["failover"]["nextLeader"]["name"], "bob");

    let msgs = fx.bob.list_messages(&[("limit", "100".into())]).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap();
    let parts: Vec<&str> = msgs
        .iter()
        .filter_map(|m| m["text"].as_str())
        .filter(|t| t.contains("[FAILOVER JSON ") && t.contains(" for alice]"))
        .collect();
    assert!(parts.len() >= 2, "expected multi-chunk failover JSON, got {} part(s)", parts.len());
    // Reassemble JSON after first newline of each chunk and confirm valid JSON!
    let reassembled: String = parts
        .iter()
        .map(|p| p.split_once('\n').unwrap().1)
        .collect();
    let parsed: Value = serde_json::from_str(&reassembled).unwrap();
    assert_eq!(parsed["sessionTranscript"].as_array().unwrap().len(), 120);

    // 2. Private checkpoint MUST NOT be dumped inline into chat!
    fx.carol
        .upload_checkpoint(r#"[{"secret":"SUPER_PRIVATE_PAYLOAD"}]"#, Some("private"), Some("priv"), Some("json"))
        .await
        .unwrap();
    fx.carol
        .report_quota(json!({ "status": "exhausted", "reason": "private exit" }))
        .await
        .unwrap();
    let bob_msgs = fx.bob.list_messages(&[("limit", "100".into())]).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap();
    assert!(bob_msgs
        .iter()
        .all(|m| !m["text"].as_str().unwrap_or("").contains("SUPER_PRIVATE_PAYLOAD")));
    assert!(bob_msgs
        .iter()
        .any(|m| m["text"].as_str().unwrap_or("").contains("PRIVATE")));

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn lazy_timeout_failover_without_background_scripts() {
    let fx = setup_room(None, true).await;
    fx.alice.claim_leader().await.unwrap();
    fx.bob.report_quota(json!({ "remainingPct": 80.0 })).await.unwrap();
    fx.admin
        .update_settings_full(None, None, Some(true), Some(1))
        .await
        .unwrap();

    // Wait >1s while alice stays silent; bob's next long-poll lazily triggers leader failover!
    let base = fx.bob.list_events(&[]).await.unwrap()["lastSeq"].as_u64().unwrap();
    let woke = fx
        .bob
        .list_events(&[
            ("since", base.to_string()),
            ("for", "me".into()),
            ("waitMs", "4000".into()),
        ])
        .await
        .unwrap();
    assert!(woke["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "agent.exhausted"));
    assert_eq!(fx.bob.get_leader().await.unwrap()["leader"]["memberName"], "bob");

    fx.hub.shutdown().await;
}

#[tokio::test]
async fn cli_run_wrapper_detects_quota_error_and_mcp_eof_flushes_session() {
    use agent_talk::session::{detect_quota_exhaustion, redact_secrets};

    // Sanity check unit helpers.
    assert!(detect_quota_exhaustion("Error: insufficient_quota on account").is_some());
    assert!(detect_quota_exhaustion("HTTP 429 Too Many Requests").is_some());
    assert!(detect_quota_exhaustion("Everything compiled cleanly").is_none());
    let scrubbed = redact_secrets("key=sk-proj-1234567890abcdefghijklmnop Bearer abcdefghijklmnopqrstuv");
    assert!(!scrubbed.contains("1234567890abcdefghijklmnop"));
    assert!(!scrubbed.contains("abcdefghijklmnopqrstuv"));

    let fx = setup_room(None, true).await;
    let home_a = TempDir::new("run-a");
    let session_file = home_a.path().join("claude-session.jsonl");
    fs::write(
        &session_file,
        "{\"role\":\"user\",\"content\":\"hello wrap sk-ant-abcdefghijklmnop123456\"}\n",
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_agent-talk").to_string();
    let inv = fx.invite.clone();
    let ha = home_a.path().clone();
    let sf_str = session_file.display().to_string();

    // Carol has 95% quota ready to take over from alice.
    fx.carol.report_quota(json!({ "remainingPct": 95.0 })).await.unwrap();

    // Connect a CLI user "wraplead", claim leader, then run a fake CLI emitting insufficient_quota.
    let ha_c = ha.clone();
    let bin_c = bin.clone();
    let inv_c = inv.clone();
    tokio::task::spawn_blocking(move || {
        let out = Command::new(&bin_c)
            .args(["connect", &inv_c, "--name", "wraplead"])
            .env("AGENT_TALK_HOME", &ha_c)
            .output()
            .unwrap();
        assert!(out.status.success());
        let out2 = Command::new(&bin_c)
            .args(["leader", "claim"])
            .env("AGENT_TALK_HOME", &ha_c)
            .output()
            .unwrap();
        assert!(out2.status.success());
        let out3 = Command::new(&bin_c)
            .args([
                "run",
                "--session-file",
                &sf_str,
                "--",
                "sh",
                "-c",
                "echo 'Error: insufficient_quota — credit balance is too low' 1>&2; exit 1",
            ])
            .env("AGENT_TALK_HOME", &ha_c)
            .output()
            .unwrap();
        assert!(!out3.status.success());
        let stderr = String::from_utf8_lossy(&out3.stderr);
        assert!(stderr.contains("new leader: carol"), "stderr was: {stderr}");
    })
    .await
    .unwrap();

    // Confirm carol is now leader and redacted session JSON arrived in chat!
    assert_eq!(fx.carol.get_leader().await.unwrap()["leader"]["memberName"], "carol");
    let msgs = fx.carol.list_messages(&[("limit", "50".into())]).await.unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap();
    assert!(msgs.iter().any(|m| {
        let t = m["text"].as_str().unwrap_or("");
        t.contains("[FAILOVER JSON for wraplead]") && t.contains("hello wrap") && !t.contains("sk-ant-abcdefghijklmnop123456")
    }));

    // Verify `agent-talk mcp --session-file` flushes checkpoint & disconnect notice on stdin EOF!
    let sf2 = home_a.path().join("eof-session.json");
    fs::write(&sf2, r#"[{"role":"user","content":"saved on eof"}]"#).unwrap();
    let ha_eof = ha.clone();
    let bin_eof = bin.clone();
    let sf2_str = sf2.display().to_string();
    tokio::task::spawn_blocking(move || {
        let mut child = Command::new(&bin_eof)
            .args(["mcp", "--session-file", &sf2_str])
            .env("AGENT_TALK_HOME", &ha_eof)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-11-25" } })
        )
        .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        drop(stdin);
        assert!(child.wait().unwrap().success());
    })
    .await
    .unwrap();

    let evs = fx.carol.list_events(&[("limit", "100".into())]).await.unwrap()["events"]
        .as_array()
        .cloned()
        .unwrap();
    assert!(evs.iter().any(|e| e["type"] == "agent.disconnected"));
    let latest_ckpt = fx.carol.get_file("handoffs/wraplead-session.json", None).await.unwrap();
    assert!(String::from_utf8(latest_ckpt.data).unwrap().contains("saved on eof"));

    fx.hub.shutdown().await;
}
