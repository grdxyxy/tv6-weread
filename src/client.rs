//! HTTP client for the official gateway and the Web reader APIs.
//!
//! Request shapes follow weread.koplugin `weread/lib/client.lua` (v1.7.1).
//! When a mock endpoint is configured, requests are sent to
//! `{endpoint}/__proxy?url=` and credentials are not forwarded, same as the plugin.

use crate::protocol::{
    params_to_json, reader_url, urlencode, GATEWAY_URL, SKILL_VERSION, USER_AGENT,
};
use crate::store::Store;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug)]
pub struct ClientError {
    pub message: String,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", redact(&self.message))
    }
}
impl std::error::Error for ClientError {}

pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for needle in [
        "wrk-",
        "wr_skey=",
        "wr_rt=",
        "wr_vid=",
        "accessToken",
        "refreshToken",
        "apikey",
        "api_key",
        "Authorization",
        "Bearer ",
        "mock-access-token",
        "mock-api-key",
        "mock-refresh-token",
    ] {
        if let Some(pos) = out.find(needle) {
            let end = (pos + needle.len() + 8).min(out.len());
            out.replace_range(pos..end, "[redacted]");
        }
    }
    out
}

impl From<ureq::Error> for ClientError {
    fn from(value: ureq::Error) -> Self {
        Self {
            message: redact(&value.to_string()),
        }
    }
}
impl From<std::io::Error> for ClientError {
    fn from(value: std::io::Error) -> Self {
        Self {
            message: value.to_string(),
        }
    }
}
impl From<String> for ClientError {
    fn from(message: String) -> Self {
        Self {
            message: redact(&message),
        }
    }
}
impl From<&str> for ClientError {
    fn from(message: &str) -> Self {
        Self {
            message: redact(message),
        }
    }
}

#[derive(Clone)]
pub struct Client {
    store: Arc<Mutex<Store>>,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(store: Arc<Mutex<Store>>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(20))
            .redirects(0)
            .user_agent(USER_AGENT)
            .build();
        Self { store, agent }
    }

    fn mock_endpoint(&self) -> Option<String> {
        self.store
            .lock()
            .ok()
            .and_then(|s| s.settings.mock_endpoint.clone())
    }

    fn resolve_url(&self, url: &str) -> String {
        if let Some(endpoint) = self.mock_endpoint() {
            format!(
                "{}/__proxy?url={}",
                endpoint.trim_end_matches('/'),
                urlencode(url)
            )
        } else {
            url.to_string()
        }
    }

    fn apply_cookies(&self, mut req: ureq::Request, skip_cookie: bool) -> ureq::Request {
        if skip_cookie || self.mock_endpoint().is_some() {
            return req;
        }
        if let Ok(store) = self.store.lock() {
            let header = store.cookie_header();
            if !header.is_empty() {
                req = req.set("Cookie", &header);
            }
        }
        req
    }

    fn set_cookie_values(response: &ureq::Response) -> Vec<String> {
        response
            .all("set-cookie")
            .into_iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn persist_cookies(&self, response: &ureq::Response) {
        if self.mock_endpoint().is_some() {
            return;
        }
        let sets = Self::set_cookie_values(response);
        if sets.is_empty() {
            return;
        }
        if let Ok(mut store) = self.store.lock() {
            for set in &sets {
                store.merge_set_cookie(set);
            }
            let _ = store.save();
        }
    }

    fn read_json(&self, resp: ureq::Response) -> Result<Value, ClientError> {
        let text = read_text(resp)?;
        serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}").into())
    }

    pub fn get_json(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        skip_cookie: bool,
    ) -> Result<Value, ClientError> {
        let (value, _) = self.get_json_ex(url, extra_headers, skip_cookie, true)?;
        Ok(value)
    }

    /// GET JSON, optionally skipping the store cookie jar and persistence.
    /// Returns response Set-Cookie values (for a login session jar).
    pub fn get_json_ex(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        skip_cookie: bool,
        persist: bool,
    ) -> Result<(Value, Vec<String>), ClientError> {
        let resolved = self.resolve_url(url);
        let mut req = self
            .agent
            .get(&resolved)
            .set("Accept", "application/json, text/plain, */*")
            .set("User-Agent", USER_AGENT);
        req = self.apply_cookies(req, skip_cookie);
        for (k, v) in extra_headers {
            req = req.set(k, v);
        }
        let resp = req.call()?;
        if !(200..300).contains(&resp.status()) {
            return Err(format!("HTTP {}", resp.status()).into());
        }
        let sets = Self::set_cookie_values(&resp);
        if persist {
            self.persist_cookies(&resp);
        }
        Ok((self.read_json(resp)?, sets))
    }

    pub fn get_text(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        skip_cookie: bool,
    ) -> Result<String, ClientError> {
        let (text, _) = self.get_text_ex(url, extra_headers, skip_cookie, true)?;
        Ok(text)
    }

    pub fn get_text_ex(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        skip_cookie: bool,
        persist: bool,
    ) -> Result<(String, Vec<String>), ClientError> {
        let resolved = self.resolve_url(url);
        let mut req = self
            .agent
            .get(&resolved)
            .set(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .set("User-Agent", USER_AGENT);
        req = self.apply_cookies(req, skip_cookie);
        for (k, v) in extra_headers {
            req = req.set(k, v);
        }
        let resp = req.call()?;
        if !(200..300).contains(&resp.status()) {
            return Err(format!("HTTP {}", resp.status()).into());
        }
        let sets = Self::set_cookie_values(&resp);
        if persist {
            self.persist_cookies(&resp);
        }
        Ok((read_text(resp)?, sets))
    }

    pub fn post_json(
        &self,
        url: &str,
        body: &Value,
        extra_headers: &[(&str, &str)],
        skip_cookie: bool,
    ) -> Result<Value, ClientError> {
        let resolved = self.resolve_url(url);
        let mut req = self
            .agent
            .post(&resolved)
            .set("Content-Type", "application/json;charset=UTF-8")
            .set("Accept", "application/json, text/plain, */*")
            .set("Origin", "https://weread.qq.com")
            .set("Referer", "https://weread.qq.com/")
            .set("User-Agent", USER_AGENT);
        req = self.apply_cookies(req, skip_cookie);
        for (k, v) in extra_headers {
            req = req.set(k, v);
        }
        let resp = req.send_string(&body.to_string())?;
        if !(200..300).contains(&resp.status()) {
            return Err(format!("HTTP {}", resp.status()).into());
        }
        // Shard endpoints return raw text, not JSON.
        let text = read_text(resp)?;
        if text.trim_start().starts_with('{') || text.trim_start().starts_with('[') {
            serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}").into())
        } else {
            Ok(Value::String(text))
        }
    }

    pub fn gateway(&self, api_name: &str, params: Value) -> Result<Value, ClientError> {
        let api_key = self
            .store
            .lock()
            .map_err(|_| "settings lock")?
            .settings
            .api_key
            .clone();
        if api_key.is_empty() {
            return Err("WeRead API key is not configured".into());
        }
        let mut payload = serde_json::Map::new();
        payload.insert("api_name".into(), api_name.into());
        payload.insert("skill_version".into(), SKILL_VERSION.into());
        if let Some(obj) = params.as_object() {
            for (k, v) in obj {
                if k != "api_name" && k != "skill_version" {
                    payload.insert(k.clone(), v.clone());
                }
            }
        }
        let auth = format!("Bearer {api_key}");
        self.post_json(
            GATEWAY_URL,
            &Value::Object(payload),
            &[("Authorization", &auth)],
            true,
        )
    }

    pub fn get_shelf(&self) -> Result<Value, ClientError> {
        self.gateway("/shelf/sync", json_empty())
    }

    /// GET a binary body (bookshelf covers). Skips cookies and does not persist
    /// Set-Cookie, matching the plugin `get_binary(..., { skip_cookie = true })`.
    /// Errors never include the URL.
    pub fn get_binary(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, ClientError> {
        let resolved = self.resolve_url(url);
        let req = self
            .agent
            .get(&resolved)
            .set("Accept", "*/*")
            .set("Referer", "https://weread.qq.com/")
            .set("User-Agent", USER_AGENT);
        let req = self.apply_cookies(req, true);
        let resp = req
            .call()
            .map_err(|_| ClientError::from("cover download failed"))?;
        if !(200..300).contains(&resp.status()) {
            return Err(format!("HTTP {}", resp.status()).into());
        }
        let mut reader = resp.into_reader();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        loop {
            let n = reader
                .read(&mut tmp)
                .map_err(|_| ClientError::from("cover download failed"))?;
            if n == 0 {
                break;
            }
            if buf.len().saturating_add(n) > max_bytes {
                return Err("cover response is too large".into());
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if buf.len() < 16 {
            return Err("cover response is empty or truncated".into());
        }
        Ok(buf)
    }

    pub fn get_book_info(&self, book_id: &str) -> Result<Value, ClientError> {
        self.gateway("/book/info", serde_json::json!({"bookId": book_id}))
    }

    pub fn get_progress(&self, book_id: &str) -> Result<Value, ClientError> {
        self.gateway(
            "/book/getprogress",
            serde_json::json!({"bookId": book_id}),
        )
    }

    pub fn get_web_progress(&self, book_id: &str) -> Result<Value, ClientError> {
        let url = format!(
            "{}?bookId={}&_={}",
            crate::protocol::WEB_PROGRESS_URL,
            urlencode(book_id),
            now_ms()
        );
        self.get_json(
            &url,
            &[("Referer", &reader_url(book_id, None))],
            false,
        )
    }

    pub fn renew_cookie(&self) -> Result<Value, ClientError> {
        let body = serde_json::json!({"rq": "%2Fweb%2Fbook%2Fread", "ql": false});
        let result = self.post_json(crate::protocol::RENEWAL_URL, &body, &[], false)?;
        if !crate::protocol::is_success_response(&result) {
            return Err("Cookie renewal response did not include succ=1".into());
        }
        Ok(result)
    }

    pub fn fetch_reader_html(
        &self,
        book_id: &str,
        chapter_uid: Option<&str>,
    ) -> Result<String, ClientError> {
        let url = reader_url(book_id, chapter_uid);
        self.get_text(&url, &[("Referer", "https://weread.qq.com/")], false)
    }

    pub fn fetch_chapter_infos(&self, book_id: &str) -> Result<Value, ClientError> {
        let body = serde_json::json!({"bookIds": [book_id]});
        self.post_json(
            crate::protocol::CHAPTER_INFOS_URL,
            &body,
            &[("Referer", &reader_url(book_id, None))],
            false,
        )
    }

    pub fn fetch_chapter_shard(
        &self,
        book_id: &str,
        endpoint: &str,
        params: &BTreeMap<String, Value>,
    ) -> Result<String, ClientError> {
        let url = format!("https://weread.qq.com/web/book/chapter/{endpoint}");
        let result = self.post_json(
            &url,
            &params_to_json(params),
            &[("Referer", &reader_url(book_id, None))],
            false,
        )?;
        match result {
            Value::String(s) => Ok(s),
            other => Ok(other.to_string()),
        }
    }

    pub fn report_read(
        &self,
        payload: &BTreeMap<String, Value>,
        referer: &str,
    ) -> Result<Value, ClientError> {
        self.post_json(
            crate::protocol::WEB_READ_URL,
            &params_to_json(payload),
            &[("Referer", referer)],
            false,
        )
    }
}

fn json_empty() -> Value {
    serde_json::json!({})
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn read_text(resp: ureq::Response) -> Result<String, ClientError> {
    let mut s = String::new();
    resp.into_reader().read_to_string(&mut s)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redact_hides_tokens() {
        let s = redact("cookie wr_skey=supersecret and Bearer wrk-1234");
        assert!(!s.contains("supersecret"));
        assert!(!s.contains("wrk-1234"));
        assert!(s.contains("[redacted]"));
    }
}
