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
    assert_eq!(tools.len(), 26);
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
