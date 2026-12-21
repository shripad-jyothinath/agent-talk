use agent_talk::redis_backend::RedisBackend;
use agent_talk::server::{build_router, AppState};
use agent_talk::store::HubStore;
use std::sync::Arc;
use tower::ServiceBuilder;
use vercel_runtime::axum::VercelLayer;
use vercel_runtime::Error;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let redis = Arc::new(
        RedisBackend::from_env()
            .expect("Set UPSTASH_REDIS_REST_URL and UPSTASH_REDIS_REST_TOKEN for Vercel deployment"),
    );
    let hub_name = std::env::var("AGENT_TALK_HUB_NAME").unwrap_or_else(|_| "agent-talk".to_string());
    let admin_token = std::env::var("AGENT_TALK_ADMIN_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let public_url = std::env::var("AGENT_TALK_PUBLIC_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("VERCEL_PROJECT_PRODUCTION_URL").ok().map(|u| format!("https://{u}")))
        .or_else(|| std::env::var("VERCEL_URL").ok().map(|u| format!("https://{u}")))
        .unwrap_or_else(|| "https://localhost".to_string());
    let cors = std::env::var("AGENT_TALK_CORS")
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(true);
    let max_file_bytes: usize = std::env::var("AGENT_TALK_MAX_FILE_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4 * 1024 * 1024); // Stay safely under Vercel's 4.5 MB request body limit.

    let data_dir = std::env::temp_dir().join("agent-talk-vercel");
    let store = HubStore::open_with_redis(
        &data_dir,
        &hub_name,
        admin_token,
        max_file_bytes,
        redis.clone(),
    )
    .await
    .map_err(|e| Error::from(e.message))?;

    if store.first_room().is_none() {
        let _ = store.create_room("general", true);
        let _ = store.flush_to_redis(&redis).await;
    }

    let state = AppState::new(store, cors, public_url, Some(redis));
    let router = build_router(state, max_file_bytes);
    let app = ServiceBuilder::new()
        .layer(VercelLayer::new())
        .service(router);
    vercel_runtime::run(app).await
}
