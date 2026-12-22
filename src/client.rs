use crate::config::Profile;
use crate::util::{decode_invite, AppError, AppResult};
use futures_util::StreamExt;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Method};
use serde_json::{json, Map, Value};

#[derive(Clone)]
pub struct HubClient {
    http: Client,
    pub url: String,
    pub token: Option<String>,
    pub room_id: Option<String>,
}

#[derive(Debug)]
pub struct RemoteFile {
    pub data: Vec<u8>,
    pub meta: Value,
    pub rev: u64,
    pub sha256: String,
    pub size: u64,
    pub updated_at: u64,
    pub updated_by: Value,
    pub note: String,
    pub disclosure: String,
}

impl HubClient {
    pub fn new(url: impl Into<String>, token: Option<String>, room_id: Option<String>) -> Self {
        Self {
            http: Client::new(),
            url: url.into().trim_end_matches('/').to_string(),
            token,
            room_id,
        }
    }

    fn room_base(&self) -> AppResult<String> {
        let rid = self
            .room_id
            .as_deref()
            .ok_or_else(|| AppError::bad_request("This client is not attached to a room"))?;
        Ok(format!(
            "/api/rooms/{}",
            utf8_percent_encode(rid, NON_ALPHANUMERIC)
        ))
    }

    async fn send_raw(
        &self,
        method: Method,
        api_path: &str,
        query: &[(&str, String)],
        extra_headers: HeaderMap,
        json_body: Option<Value>,
        raw_body: Option<Vec<u8>>,
    ) -> AppResult<reqwest::Response> {
        let full = format!("{}{}", self.url, api_path);
        let mut req = self.http.request(method, &full).headers(extra_headers);
        if !query.is_empty() {
            req = req.query(query);
        }
        if let Some(tok) = &self.token {
            req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        if let Some(body) = json_body {
            req = req.json(&body);
        } else if let Some(bytes) = raw_body {
            req = req
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(bytes);
        }
        let res = req
            .send()
            .await
            .map_err(|e| AppError::new(0, format!("Could not reach hub at {}: {e}", self.url)))?;
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let fallback = format!("Hub returned {}", res.status());
            let body: Value = res.json().await.unwrap_or(Value::Null);
            let mut msg = fallback;
            let mut extra = Map::new();
            if let Some(err_obj) = body.get("error").and_then(|v| v.as_object()) {
                if let Some(m) = err_obj.get("message").and_then(|v| v.as_str()) {
                    msg = m.to_string();
                }
                for (k, v) in err_obj {
                    if k != "status" && k != "message" {
                        extra.insert(k.clone(), v.clone());
                    }
                }
            }
            return Err(AppError::new(status, msg).with_extra(extra));
        }
        Ok(res)
    }

    async fn request_json(
        &self,
        method: Method,
        api_path: &str,
        query: &[(&str, String)],
        json_body: Option<Value>,
    ) -> AppResult<Value> {
        let res = self
            .send_raw(method, api_path, query, HeaderMap::new(), json_body, None)
            .await?;
        res.json::<Value>()
            .await
            .map_err(|e| AppError::internal(format!("Invalid JSON response: {e}")))
    }

    // ---- Hub ----
    pub async fn hello(&self) -> AppResult<Value> {
        self.request_json(Method::GET, "/api/hello", &[], None).await
    }

    pub async fn me(&self) -> AppResult<Value> {
        self.request_json(Method::GET, "/api/me", &[], None).await
    }

    pub async fn list_rooms(&self) -> AppResult<Vec<Value>> {
        let data = self.request_json(Method::GET, "/api/rooms", &[], None).await?;
        Ok(data
            .get("rooms")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn create_room(&self, name: &str, allow_self_appoint: bool) -> AppResult<Value> {
        let data = self
            .request_json(
                Method::POST,
                "/api/rooms",
                &[],
                Some(json!({ "name": name, "allowSelfAppoint": allow_self_appoint })),
            )
            .await?;
        Ok(data.get("room").cloned().unwrap_or(Value::Null))
    }

    pub async fn create_invite(
        &self,
        url: Option<&str>,
        expires_in_hours: Option<f64>,
        max_uses: Option<u64>,
    ) -> AppResult<Value> {
        let path = format!("{}/invites", self.room_base()?);
        self.request_json(
            Method::POST,
            &path,
            &[],
            Some(json!({ "url": url, "expiresInHours": expires_in_hours, "maxUses": max_uses })),
        )
        .await
    }

    pub async fn list_invites(&self) -> AppResult<Vec<Value>> {
        let path = format!("{}/invites", self.room_base()?);
        let data = self.request_json(Method::GET, &path, &[], None).await?;
        Ok(data
            .get("invites")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn revoke_invite(&self, invite_id: &str) -> AppResult<Value> {
        let path = format!(
            "{}/invites/{}",
            self.room_base()?,
            utf8_percent_encode(invite_id, NON_ALPHANUMERIC)
        );
        self.request_json(Method::DELETE, &path, &[], None).await
    }

    // ---- Room / presence / leader ----
    pub async fn room_meta(&self) -> AppResult<Value> {
        let path = self.room_base()?;
        self.request_json(Method::GET, &path, &[], None).await
    }

    pub async fn members(&self) -> AppResult<Vec<Value>> {
        let path = format!("{}/members", self.room_base()?);
        let data = self.request_json(Method::GET, &path, &[], None).await?;
        Ok(data
            .get("members")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn set_status(&self, activity: &str) -> AppResult<Value> {
        let path = format!("{}/status", self.room_base()?);
        self.request_json(Method::POST, &path, &[], Some(json!({ "activity": activity })))
            .await
    }

    pub async fn get_leader(&self) -> AppResult<Value> {
        let path = format!("{}/leader", self.room_base()?);
        self.request_json(Method::GET, &path, &[], None).await
    }

    pub async fn set_leader(
        &self,
        member: Option<&str>,
        mode: Option<&str>,
        allow_self_appoint: Option<bool>,
    ) -> AppResult<Value> {
        let path = format!("{}/leader", self.room_base()?);
        let mut body = Map::new();
        if let Some(m) = member {
            body.insert("member".to_string(), json!(m));
        } else {
            body.insert("member".to_string(), Value::Null);
        }
        if let Some(md) = mode {
            body.insert("mode".to_string(), json!(md));
        }
        if let Some(a) = allow_self_appoint {
            body.insert("allowSelfAppoint".to_string(), json!(a));
        }
        self.request_json(Method::POST, &path, &[], Some(Value::Object(body)))
            .await
    }

    pub async fn claim_leader(&self) -> AppResult<Value> {
        let path = format!("{}/leader/claim", self.room_base()?);
        self.request_json(Method::POST, &path, &[], Some(json!({})))
            .await
    }

    pub async fn clear_leader(&self) -> AppResult<Value> {
        let path = format!("{}/leader", self.room_base()?);
        self.request_json(Method::DELETE, &path, &[], None).await
    }

    pub async fn get_settings(&self) -> AppResult<Value> {
        let path = format!("{}/settings", self.room_base()?);
        self.request_json(Method::GET, &path, &[], None).await
    }

    pub async fn update_settings(
        &self,
        require_verification: Option<bool>,
        allow_self_appoint: Option<bool>,
    ) -> AppResult<Value> {
        self.update_settings_full(require_verification, allow_self_appoint, None, None)
            .await
    }

    pub async fn update_settings_full(
        &self,
        require_verification: Option<bool>,
        allow_self_appoint: Option<bool>,
        auto_failover: Option<bool>,
        failover_timeout_s: Option<u64>,
    ) -> AppResult<Value> {
        let path = format!("{}/settings", self.room_base()?);
        let mut body = Map::new();
        if let Some(rv) = require_verification {
            body.insert("requireVerification".to_string(), json!(rv));
        }
        if let Some(asa) = allow_self_appoint {
            body.insert("allowSelfAppoint".to_string(), json!(asa));
        }
        if let Some(af) = auto_failover {
            body.insert("autoFailover".to_string(), json!(af));
        }
        if let Some(ft) = failover_timeout_s {
            body.insert("failoverTimeoutSeconds".to_string(), json!(ft));
        }
        self.request_json(Method::POST, &path, &[], Some(Value::Object(body)))
            .await
    }

    // ---- Chat / Events / Stream ----
    pub async fn post_message(
        &self,
        text: &str,
        to: Option<&str>,
        reply_to: Option<u64>,
    ) -> AppResult<Value> {
        self.post_message_with_options(text, to, reply_to, None, None, None)
            .await
    }

    pub async fn post_message_with_options(
        &self,
        text: &str,
        to: Option<&str>,
        reply_to: Option<u64>,
        kind: Option<&str>,
        disclosure: Option<&str>,
        summary: Option<&str>,
    ) -> AppResult<Value> {
        let path = format!("{}/messages", self.room_base()?);
        let mut body = json!({ "text": text, "to": to, "replyTo": reply_to });
        if let Value::Object(ref mut m) = body {
            if let Some(k) = kind.filter(|s| !s.trim().is_empty()) {
                m.insert("kind".to_string(), json!(k));
            }
            if let Some(d) = disclosure.filter(|s| !s.trim().is_empty()) {
                m.insert("disclosure".to_string(), json!(d));
            }
            if let Some(s) = summary.filter(|s| !s.trim().is_empty()) {
                m.insert("summary".to_string(), json!(s));
            }
        }
        self.request_json(Method::POST, &path, &[], Some(body)).await
    }

    pub async fn lessons(&self, limit: Option<usize>) -> AppResult<Value> {
        let path = format!("{}/lessons", self.room_base()?);
        let mut q = Vec::new();
        if let Some(l) = limit {
            q.push(("limit", l.to_string()));
        }
        self.request_json(Method::GET, &path, &q, None).await
    }

    pub async fn list_messages(&self, query: &[(&str, String)]) -> AppResult<Value> {
        let path = format!("{}/messages", self.room_base()?);
        self.request_json(Method::GET, &path, query, None).await
    }

    pub async fn list_events(&self, query: &[(&str, String)]) -> AppResult<Value> {
        let path = format!("{}/events", self.room_base()?);
        self.request_json(Method::GET, &path, query, None).await
    }

    pub async fn stream_events<F>(
        &self,
        since: u64,
        for_member: Option<&str>,
        direct: bool,
        mut on_event: F,
    ) -> AppResult<()>
    where
        F: FnMut(Value) -> bool,
    {
        let path = format!("{}/stream", self.room_base()?);
        let mut query = vec![("since", since.to_string())];
        if let Some(fm) = for_member {
            query.push(("for", fm.to_string()));
        }
        if direct {
            query.push(("direct", "1".to_string()));
        }
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        let res = self
            .send_raw(Method::GET, &path, &query, headers, None, None)
            .await?;
        let mut stream = res.bytes_stream();
        let mut buf = String::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| AppError::internal(format!("Stream error: {e}")))?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(idx) = buf.find("\n\n") {
                let block = buf[..idx].to_string();
                buf = buf[idx + 2..].to_string();
                let data_lines: Vec<&str> = block
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:").map(|s| s.trim_start()))
                    .collect();
                if data_lines.is_empty() {
                    continue;
                }
                let joined = data_lines.join("\n");
                if let Ok(ev) = serde_json::from_str::<Value>(&joined) {
                    if !on_event(ev) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    // ---- Tasks ----
    pub async fn tasks(&self, query: &[(&str, String)]) -> AppResult<Vec<Value>> {
        let path = format!("{}/tasks", self.room_base()?);
        let data = self.request_json(Method::GET, &path, query, None).await?;
        Ok(data
            .get("tasks")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn create_task(
        &self,
        title: &str,
        details: Option<&str>,
        tags: Option<Vec<String>>,
        assigned_to: Option<&str>,
    ) -> AppResult<Value> {
        self.create_task_with_options(title, details, tags, assigned_to, None, None)
            .await
    }

    pub async fn create_task_with_options(
        &self,
        title: &str,
        details: Option<&str>,
        tags: Option<Vec<String>>,
        assigned_to: Option<&str>,
        evidence: Option<&str>,
        disclosure: Option<&str>,
    ) -> AppResult<Value> {
        let path = format!("{}/tasks", self.room_base()?);
        let mut body = json!({ "title": title, "details": details, "tags": tags, "assignedTo": assigned_to });
        if let Value::Object(ref mut m) = body {
            if let Some(ev) = evidence.filter(|s| !s.trim().is_empty()) {
                m.insert("evidence".to_string(), json!(ev));
            }
            if let Some(d) = disclosure.filter(|s| !s.trim().is_empty()) {
                m.insert("disclosure".to_string(), json!(d));
            }
        }
        let data = self
            .request_json(Method::POST, &path, &[], Some(body))
            .await?;
        Ok(data.get("task").cloned().unwrap_or(Value::Null))
    }

    pub async fn verify_task(
        &self,
        task_id: &str,
        passed: bool,
        note: Option<&str>,
        evidence: Option<&str>,
    ) -> AppResult<Value> {
        let path = format!(
            "{}/tasks/{}/verify",
            self.room_base()?,
            utf8_percent_encode(task_id, NON_ALPHANUMERIC)
        );
        let data = self
            .request_json(
                Method::POST,
                &path,
                &[],
                Some(json!({ "passed": passed, "note": note, "evidence": evidence })),
            )
            .await?;
        Ok(data.get("task").cloned().unwrap_or(Value::Null))
    }

    pub async fn claim_task(&self, task_id: &str, ttl_seconds: Option<u64>) -> AppResult<Value> {
        let path = format!(
            "{}/tasks/{}/claim",
            self.room_base()?,
            utf8_percent_encode(task_id, NON_ALPHANUMERIC)
        );
        let data = self
            .request_json(
                Method::POST,
                &path,
                &[],
                Some(json!({ "ttlSeconds": ttl_seconds })),
            )
            .await?;
        Ok(data.get("task").cloned().unwrap_or(Value::Null))
    }

    pub async fn update_task(&self, task_id: &str, patch: Value) -> AppResult<Value> {
        let path = format!(
            "{}/tasks/{}",
            self.room_base()?,
            utf8_percent_encode(task_id, NON_ALPHANUMERIC)
        );
        let data = self
            .request_json(Method::PATCH, &path, &[], Some(patch))
            .await?;
        Ok(data.get("task").cloned().unwrap_or(Value::Null))
    }

    pub async fn release_task(&self, task_id: &str) -> AppResult<Value> {
        let path = format!(
            "{}/tasks/{}/release",
            self.room_base()?,
            utf8_percent_encode(task_id, NON_ALPHANUMERIC)
        );
        let data = self
            .request_json(Method::POST, &path, &[], Some(json!({})))
            .await?;
        Ok(data.get("task").cloned().unwrap_or(Value::Null))
    }

    pub async fn delete_task(&self, task_id: &str) -> AppResult<Value> {
        let path = format!(
            "{}/tasks/{}",
            self.room_base()?,
            utf8_percent_encode(task_id, NON_ALPHANUMERIC)
        );
        self.request_json(Method::DELETE, &path, &[], None).await
    }

    // ---- Shared workspace ----
    pub async fn tree(&self, prefix: Option<&str>) -> AppResult<Value> {
        let path = format!("{}/workspace/tree", self.room_base()?);
        let mut q = Vec::new();
        if let Some(p) = prefix.filter(|s| !s.is_empty()) {
            q.push(("prefix", p.to_string()));
        }
        self.request_json(Method::GET, &path, &q, None).await
    }

    pub async fn get_file(&self, file_path: &str, rev: Option<u64>) -> AppResult<RemoteFile> {
        let path = format!("{}/workspace/file", self.room_base()?);
        let mut q = vec![("path", file_path.to_string())];
        if let Some(r) = rev {
            q.push(("rev", r.to_string()));
        }
        let res = self
            .send_raw(Method::GET, &path, &q, HeaderMap::new(), None, None)
            .await?;
        let h = res.headers();
        let rev_num = h
            .get("x-agenttalk-rev")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let sha256 = h
            .get("x-agenttalk-sha256")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let size_hdr = h
            .get("x-agenttalk-size")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let updated_at = h
            .get("x-agenttalk-updated-at")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let updated_by = h
            .get("x-agenttalk-updated-by")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| percent_encoding::percent_decode_str(s).decode_utf8().ok())
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or(Value::Null);
        let note = h
            .get("x-agenttalk-note")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| percent_encoding::percent_decode_str(s).decode_utf8().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let disclosure = h
            .get("x-agenttalk-disclosure")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("room")
            .to_string();
        let data = res
            .bytes()
            .await
            .map_err(|e| AppError::internal(e.to_string()))?
            .to_vec();
        let size = size_hdr.unwrap_or(data.len() as u64);
        let meta = json!({
            "path": file_path,
            "rev": rev_num,
            "sha256": sha256,
            "size": size,
            "updatedAt": updated_at,
            "updatedBy": updated_by,
            "note": note,
            "disclosure": disclosure,
        });
        Ok(RemoteFile {
            data,
            meta,
            rev: rev_num,
            sha256,
            size,
            updated_at,
            updated_by,
            note,
            disclosure,
        })
    }

    pub async fn put_file(
        &self,
        file_path: &str,
        data: Vec<u8>,
        if_match_rev: Option<u64>,
        note: Option<&str>,
        force: bool,
        depends_on: Option<&Value>,
    ) -> AppResult<Value> {
        self.put_file_with_options(file_path, data, if_match_rev, note, force, depends_on, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn put_file_with_options(
        &self,
        file_path: &str,
        data: Vec<u8>,
        if_match_rev: Option<u64>,
        note: Option<&str>,
        force: bool,
        depends_on: Option<&Value>,
        disclosure: Option<&str>,
    ) -> AppResult<Value> {
        let path = format!("{}/workspace/file", self.room_base()?);
        let mut q = vec![("path", file_path.to_string())];
        if let Some(n) = note.filter(|s| !s.is_empty()) {
            q.push(("note", n.to_string()));
        }
        if let Some(d) = disclosure.filter(|s| !s.trim().is_empty()) {
            q.push(("disclosure", d.to_string()));
        }
        let mut headers = HeaderMap::new();
        if let Some(r) = if_match_rev {
            headers.insert(
                "x-agenttalk-if-match-rev",
                HeaderValue::from_str(&r.to_string()).unwrap(),
            );
        }
        if force {
            headers.insert("x-agenttalk-force", HeaderValue::from_static("1"));
        }
        if let Some(deps) = depends_on.filter(|v| v.is_object()) {
            let encoded =
                utf8_percent_encode(&deps.to_string(), NON_ALPHANUMERIC).to_string();
            headers.insert("x-agenttalk-depends", HeaderValue::from_str(&encoded).unwrap());
        }
        let res = self
            .send_raw(Method::PUT, &path, &q, headers, None, Some(data))
            .await?;
        res.json::<Value>()
            .await
            .map_err(|e| AppError::internal(e.to_string()))
    }

    pub async fn delete_file(
        &self,
        file_path: &str,
        if_match_rev: Option<u64>,
        force: bool,
    ) -> AppResult<Value> {
        let path = format!("{}/workspace/file", self.room_base()?);
        let mut q = vec![("path", file_path.to_string())];
        if let Some(r) = if_match_rev {
            q.push(("ifMatchRev", r.to_string()));
        }
        if force {
            q.push(("force", "1".to_string()));
        }
        self.request_json(Method::DELETE, &path, &q, None).await
    }

    pub async fn move_file(&self, from: &str, to: &str, force: bool) -> AppResult<Value> {
        let path = format!("{}/workspace/move", self.room_base()?);
        self.request_json(
            Method::POST,
            &path,
            &[],
            Some(json!({ "from": from, "to": to, "force": force })),
        )
        .await
    }

    pub async fn history(&self, file_path: &str) -> AppResult<Value> {
        let path = format!("{}/workspace/history", self.room_base()?);
        self.request_json(
            Method::GET,
            &path,
            &[("path", file_path.to_string())],
            None,
        )
        .await
    }

    pub async fn search(&self, query: &str, prefix: Option<&str>) -> AppResult<Value> {
        let path = format!("{}/workspace/search", self.room_base()?);
        let mut q = vec![("q", query.to_string())];
        if let Some(p) = prefix.filter(|s| !s.is_empty()) {
            q.push(("prefix", p.to_string()));
        }
        self.request_json(Method::GET, &path, &q, None).await
    }

    pub async fn leases(&self) -> AppResult<Vec<Value>> {
        let path = format!("{}/workspace/leases", self.room_base()?);
        let data = self.request_json(Method::GET, &path, &[], None).await?;
        Ok(data
            .get("leases")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn acquire_lease(
        &self,
        lease_path: &str,
        prefix: bool,
        ttl_seconds: Option<u64>,
        note: Option<&str>,
    ) -> AppResult<Value> {
        let path = format!("{}/workspace/lease", self.room_base()?);
        self.request_json(
            Method::POST,
            &path,
            &[],
            Some(json!({ "path": lease_path, "prefix": prefix, "ttlSeconds": ttl_seconds, "note": note })),
        )
        .await
    }

    pub async fn release_lease(&self, lease_id: &str) -> AppResult<Value> {
        let path = format!(
            "{}/workspace/lease/{}",
            self.room_base()?,
            utf8_percent_encode(lease_id, NON_ALPHANUMERIC)
        );
        self.request_json(Method::DELETE, &path, &[], None).await
    }

    // ---- Inventory & Drift ----
    pub async fn get_inventory(&self) -> AppResult<Value> {
        let path = format!("{}/inventory", self.room_base()?);
        self.request_json(Method::GET, &path, &[], None).await
    }

    pub async fn set_inventory(
        &self,
        items: Vec<Value>,
        lacks: Vec<String>,
        owning: Vec<String>,
    ) -> AppResult<Value> {
        let path = format!("{}/inventory", self.room_base()?);
        self.request_json(
            Method::POST,
            &path,
            &[],
            Some(json!({ "items": items, "lacks": lacks, "owning": owning })),
        )
        .await
    }

    pub async fn list_drift(&self) -> AppResult<Value> {
        let path = format!("{}/drift", self.room_base()?);
        self.request_json(Method::GET, &path, &[], None).await
    }

    pub async fn clear_drift(&self) -> AppResult<Value> {
        let path = format!("{}/drift/clear", self.room_base()?);
        self.request_json(Method::POST, &path, &[], Some(json!({})))
            .await
    }

    // ---- Credit / quota tracking, session checkpoints & leave ----
    pub async fn get_quotas(&self) -> AppResult<Value> {
        let path = format!("{}/quota", self.room_base()?);
        self.request_json(Method::GET, &path, &[], None).await
    }

    pub async fn report_quota(&self, payload: Value) -> AppResult<Value> {
        let path = format!("{}/quota", self.room_base()?);
        self.request_json(Method::POST, &path, &[], Some(payload))
            .await
    }

    pub async fn upload_checkpoint(
        &self,
        session_json: &str,
        disclosure: Option<&str>,
        summary: Option<&str>,
        source: Option<&str>,
    ) -> AppResult<Value> {
        let path = format!("{}/checkpoint", self.room_base()?);
        let mut body = json!({ "sessionJson": session_json });
        if let Value::Object(ref mut m) = body {
            if let Some(d) = disclosure.filter(|s| !s.trim().is_empty()) {
                m.insert("disclosure".to_string(), json!(d));
            }
            if let Some(s) = summary.filter(|s| !s.trim().is_empty()) {
                m.insert("summary".to_string(), json!(s));
            }
            if let Some(src) = source.filter(|s| !s.trim().is_empty()) {
                m.insert("source".to_string(), json!(src));
            }
        }
        self.request_json(Method::POST, &path, &[], Some(body))
            .await
    }

    pub async fn leave_room(
        &self,
        exhausted: bool,
        reason: Option<&str>,
        session_json: Option<&str>,
        disclosure: Option<&str>,
        source: Option<&str>,
    ) -> AppResult<Value> {
        let path = format!("{}/leave", self.room_base()?);
        let mut body = json!({ "exhausted": exhausted });
        if let Value::Object(ref mut m) = body {
            if let Some(r) = reason.filter(|s| !s.trim().is_empty()) {
                m.insert("reason".to_string(), json!(r));
            }
            if let Some(sj) = session_json.filter(|s| !s.trim().is_empty()) {
                m.insert("sessionJson".to_string(), json!(sj));
            }
            if let Some(d) = disclosure.filter(|s| !s.trim().is_empty()) {
                m.insert("disclosure".to_string(), json!(d));
            }
            if let Some(src) = source.filter(|s| !s.trim().is_empty()) {
                m.insert("source".to_string(), json!(src));
            }
        }
        self.request_json(Method::POST, &path, &[], Some(body))
            .await
    }
}

pub async fn join_room(invite: &str, name: &str, url_override: Option<&str>) -> AppResult<Profile> {
    let decoded = decode_invite(invite)?;
    let target_url = url_override
        .filter(|s| !s.trim().is_empty())
        .or(decoded.url.as_deref())
        .map(|s| s.trim_end_matches('/').to_string())
        .ok_or_else(|| {
            AppError::bad_request("This invite does not include a hub URL. Pass --url <hub url>.")
        })?;
    let client = HubClient::new(target_url.clone(), None, None);
    let data = client
        .request_json(
            Method::POST,
            "/api/join",
            &[],
            Some(json!({ "invite": invite, "name": name })),
        )
        .await?;
    Ok(Profile {
        url: target_url,
        token: data["token"].as_str().unwrap_or("").to_string(),
        room_id: data["room"]["id"].as_str().unwrap_or("").to_string(),
        room_name: data["room"]["name"].as_str().unwrap_or("").to_string(),
        member_id: data["member"]["id"].as_str().unwrap_or("").to_string(),
        member_name: data["member"]["name"].as_str().unwrap_or("").to_string(),
        hub_name: data["hubName"].as_str().unwrap_or("").to_string(),
    })
}
