use crate::util::{AppError, AppResult};
use reqwest::Client;
use serde_json::Value;

/// Lightweight HTTP REST client for Upstash Redis (used on serverless platforms like Vercel).
/// Requires zero extra crates — uses the existing `reqwest` + `rustls-tls` dependency.
#[derive(Clone)]
pub struct RedisBackend {
    http: Client,
    url: String,
    token: String,
    prefix: String,
}

impl RedisBackend {
    pub fn new(url: impl Into<String>, token: impl Into<String>, prefix: impl Into<String>) -> Self {
        let p = prefix.into();
        let clean_prefix = if p.trim().is_empty() {
            "agent-talk".to_string()
        } else {
            p.trim().trim_end_matches(':').to_string()
        };
        Self {
            http: Client::new(),
            url: url.into().trim_end_matches('/').to_string(),
            token: token.into(),
            prefix: clean_prefix,
        }
    }

    pub fn from_env() -> Option<Self> {
        let url = std::env::var("UPSTASH_REDIS_REST_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        let token = std::env::var("UPSTASH_REDIS_REST_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        let prefix = std::env::var("AGENT_TALK_REDIS_PREFIX").unwrap_or_else(|_| "agent-talk".to_string());
        Some(Self::new(url, token, prefix))
    }

    pub fn key(&self, suffix: &str) -> String {
        format!("{}:{suffix}", self.prefix)
    }

    pub async fn command(&self, cmd: &[String]) -> AppResult<Value> {
        let res = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .json(cmd)
            .send()
            .await
            .map_err(|e| AppError::internal(format!("Upstash Redis request failed: {e}")))?;
        let status = res.status();
        let body: Value = res
            .json()
            .await
            .map_err(|e| AppError::internal(format!("Upstash Redis bad JSON response: {e}")))?;
        if !status.is_success() {
            let msg = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Redis HTTP error");
            return Err(AppError::internal(format!("Upstash Redis ({status}): {msg}")));
        }
        if let Some(err) = body.get("error").and_then(|v| v.as_str()) {
            return Err(AppError::internal(format!("Upstash Redis error: {err}")));
        }
        Ok(body.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn pipeline(&self, cmds: &[Vec<String>]) -> AppResult<Vec<Value>> {
        if cmds.is_empty() {
            return Ok(Vec::new());
        }
        let endpoint = format!("{}/pipeline", self.url);
        let res = self
            .http
            .post(&endpoint)
            .bearer_auth(&self.token)
            .json(cmds)
            .send()
            .await
            .map_err(|e| AppError::internal(format!("Upstash Redis pipeline failed: {e}")))?;
        let status = res.status();
        let body: Value = res
            .json()
            .await
            .map_err(|e| AppError::internal(format!("Upstash Redis pipeline bad JSON: {e}")))?;
        if !status.is_success() {
            return Err(AppError::internal(format!(
                "Upstash Redis pipeline ({status}): {body}"
            )));
        }
        let arr = body
            .as_array()
            .ok_or_else(|| AppError::internal("Upstash Redis pipeline returned non-array"))?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(err) = item.get("error").and_then(|v| v.as_str()) {
                return Err(AppError::internal(format!("Upstash Redis pipeline item error: {err}")));
            }
            out.push(item.get("result").cloned().unwrap_or(Value::Null));
        }
        Ok(out)
    }

    pub async fn get_string(&self, suffix: &str) -> AppResult<Option<String>> {
        let val = self
            .command(&["GET".to_string(), self.key(suffix)])
            .await?;
        Ok(val.as_str().map(String::from))
    }

    pub async fn set_string(&self, suffix: &str, value: &str) -> AppResult<()> {
        let _ = self
            .command(&["SET".to_string(), self.key(suffix), value.to_string()])
            .await?;
        Ok(())
    }

    pub async fn set_ex(&self, suffix: &str, value: &str, ttl_secs: u64) -> AppResult<()> {
        let _ = self
            .command(&[
                "SET".to_string(),
                self.key(suffix),
                value.to_string(),
                "EX".to_string(),
                ttl_secs.to_string(),
            ])
            .await?;
        Ok(())
    }

    pub async fn del(&self, suffix: &str) -> AppResult<()> {
        let _ = self
            .command(&["DEL".to_string(), self.key(suffix)])
            .await?;
        Ok(())
    }

    pub async fn get_version(&self) -> AppResult<u64> {
        let v = self.get_string("meta:ver").await?;
        Ok(v.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0))
    }
}
