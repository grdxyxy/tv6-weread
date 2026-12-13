//! QR login state machine, following weread.koplugin `weread/lib/qr_login.lua`.

use crate::client::{Client, ClientError};
use crate::protocol::{
    qr_confirm_url, urlencode, API_KEY_URL, LOGIN_INFO_URL, LOGIN_UID_URL, SKILLS_PAGE_URL,
    USER_INFO_URL,
};
use crate::qr::QrBitmap;
use crate::store::{
    cookie_header_from, merge_set_cookie_into, Account, Store,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SESSION_TIMEOUT_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginEvent {
    Waiting,
    NeedOtp,
    Succeeded { name: String },
    Expired,
    Failed(String),
}

#[derive(Clone)]
pub struct QrSession {
    pub uid: String,
    pub qr: QrBitmap,
    pub confirm_url: String,
    started: SystemTime,
    pub otp: String,
    /// Cookies gathered during the QR session (wr_fp plus Set-Cookie).
    pub cookies: BTreeMap<String, String>,
    /// After a completed (successful or failed) confirm, stop auto-polling.
    pub poll_halted: bool,
}

impl QrSession {
    pub fn expired(&self) -> bool {
        self.started
            .elapsed()
            .map(|d| d.as_secs() > SESSION_TIMEOUT_SECS)
            .unwrap_or(true)
    }
}

pub fn begin_login(client: &Client, store: &Arc<Mutex<Store>>) -> Result<QrSession, ClientError> {
    let fp = store
        .lock()
        .map_err(|_| "settings lock")?
        .ensure_fingerprint()
        .map_err(|e| e.to_string())?;
    let mut cookies = BTreeMap::new();
    cookies.insert("wr_fp".into(), fp);
    let cookie = cookie_header_from(&cookies);
    let (_page, page_sets) = client.get_text_ex(
        SKILLS_PAGE_URL,
        &[("Cookie", &cookie), ("Referer", "https://weread.qq.com/")],
        true,
        false,
    )?;
    for set in page_sets {
        merge_set_cookie_into(&mut cookies, &set);
    }
    let cookie = cookie_header_from(&cookies);
    let (data, uid_sets) = client.get_json_ex(
        LOGIN_UID_URL,
        &[
            ("Cookie", &cookie),
            ("Referer", SKILLS_PAGE_URL),
        ],
        true,
        false,
    )?;
    for set in uid_sets {
        merge_set_cookie_into(&mut cookies, &set);
    }
    let uid = json_text(data.get("uid"));
    if uid.is_empty() {
        return Err("WeRead did not return a valid login UID".into());
    }
    let confirm = qr_confirm_url(&uid);
    let qr = QrBitmap::encode(&confirm).map_err(|e| e.to_string())?;
    Ok(QrSession {
        uid,
        qr,
        confirm_url: confirm,
        started: SystemTime::now(),
        otp: String::new(),
        cookies,
        poll_halted: false,
    })
}

pub fn poll_login(
    client: &Client,
    session: &QrSession,
) -> Result<(Value, BTreeMap<String, String>), ClientError> {
    if session.expired() {
        return Err("The QR code has expired. Please try again.".into());
    }
    let url = format!(
        "{}?uid={}&otp={}",
        LOGIN_INFO_URL,
        urlencode(&session.uid),
        urlencode(&session.otp)
    );
    let cookie = cookie_header_from(&session.cookies);
    let mut headers: Vec<(&str, &str)> = vec![("Referer", SKILLS_PAGE_URL)];
    if !cookie.is_empty() {
        headers.push(("Cookie", &cookie));
    }
    // Short timeout: the real API long-polls; ureq will error and the app
    // treats timeouts as WAITING. The mock returns quickly.
    let (value, sets) = client.get_json_ex(&url, &headers, true, false)?;
    let mut cookies = session.cookies.clone();
    for set in sets {
        merge_set_cookie_into(&mut cookies, &set);
    }
    Ok((value, cookies))
}

/// Stringify a JSON string or number the way the plugin's `tostring()` does.
pub(crate) fn json_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn json_kind(value: Option<&Value>) -> &'static str {
    match value {
        Some(Value::String(_)) => "string",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Null) | None => "missing",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

pub fn interpret_poll(result: &Value) -> LoginEvent {
    if result.get("succeed").and_then(|v| v.as_bool()) == Some(true) {
        return LoginEvent::Succeeded {
            name: String::new(),
        };
    }
    let logic = result
        .get("logicCode")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match logic {
        "NEED_OTP" => LoginEvent::NeedOtp,
        "LOGIN_TIMEOUT" | "OTP_EXPIRED" => LoginEvent::Expired,
        "OTP_NOT_MATCH" => LoginEvent::NeedOtp,
        "WAITING" | "" => LoginEvent::Waiting,
        other => LoginEvent::Failed(if other.is_empty() {
            "Unknown login response".into()
        } else {
            other.into()
        }),
    }
}

pub fn complete_login(
    client: &Client,
    store: &Arc<Mutex<Store>>,
    login_result: &Value,
    login_cookies: &BTreeMap<String, String>,
) -> Result<Account, ClientError> {
    let vid = json_text(login_result.get("webLoginVid"));
    let access = json_text(login_result.get("accessToken"));
    let refresh = json_text(login_result.get("refreshToken"));
    // Lengths and types only — never log the values.
    eprintln!(
        "tv6-weread: complete_login fields vid_kind={} vid_len={} token_kind={} token_len={} refresh_kind={} refresh_len={}",
        json_kind(login_result.get("webLoginVid")),
        vid.len(),
        json_kind(login_result.get("accessToken")),
        access.len(),
        json_kind(login_result.get("refreshToken")),
        refresh.len()
    );
    if vid.is_empty() || access.is_empty() {
        return Err("QR login response is missing account credentials".into());
    }

    // Fresh jar from this QR session, then add the new account cookies.
    // Do not write to the store until the official API key is obtained.
    let mut cookies = login_cookies.clone();
    if let Ok(st) = store.lock() {
        let fp = st.settings.device_fingerprint.clone();
        if !fp.is_empty() {
            cookies.entry("wr_fp".into()).or_insert(fp);
        }
    }
    cookies.insert("wr_vid".into(), vid.clone());
    cookies.insert("wr_skey".into(), access.clone());
    cookies.insert("wr_ql".into(), "0".into());
    if !refresh.is_empty() {
        cookies.insert("wr_rt".into(), crate::protocol::urlencode(&refresh));
    }
    let cookie_header = cookie_header_from(&cookies);

    let user_url = format!("{}?userVid={}", USER_INFO_URL, urlencode(&vid));
    let user_info = authenticated_get(
        client,
        &user_url,
        &cookie_header,
        &vid,
        &access,
        "userInfo",
        &mut cookies,
    )?;
    let name = json_text(user_info.get("name"));
    let name = if name.is_empty() {
        "WeRead".to_string()
    } else {
        name
    };

    let mut api_key = String::new();
    let mut last_api_err = String::new();
    for attempt in 0..3 {
        match authenticated_get(
            client,
            API_KEY_URL,
            &cookie_header,
            &vid,
            &access,
            "apikeyGet",
            &mut cookies,
        ) {
            Ok(value) => {
                api_key = json_text(value.get("apikey"));
                if !api_key.is_empty() {
                    break;
                }
                last_api_err.clear();
            }
            Err(err) => {
                last_api_err = err.to_string();
                if attempt == 2
                    || !last_api_err.to_ascii_lowercase().contains("http 401")
                {
                    if attempt == 2 {
                        break;
                    }
                }
            }
        }
        if attempt < 2 {
            thread::sleep(Duration::from_millis(500));
        }
    }
    if api_key.is_empty() {
        if !last_api_err.is_empty() {
            return Err(format!(
                "No official API key was returned ({})",
                classify_login_error(&last_api_err)
            )
            .into());
        }
        return Err(
            "No official API key was returned. This account has not enabled WeRead Skill."
                .into(),
        );
    }

    let account = Account {
        name: name.clone(),
        user_vid: vid,
        login_method: "qr".into(),
        login_time: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    };
    {
        let mut st = store.lock().map_err(|_| "settings lock")?;
        st.settings.cookies = cookies;
        st.settings.api_key = api_key;
        st.settings.wr_ticket.clear();
        st.settings.wr_wrpa.clear();
        st.settings.account = account.clone();
        st.save().map_err(|e| e.to_string())?;
    }
    Ok(account)
}

fn authenticated_get(
    client: &Client,
    url: &str,
    cookie_header: &str,
    vid: &str,
    access: &str,
    stage: &str,
    cookies: &mut BTreeMap<String, String>,
) -> Result<Value, ClientError> {
    let mut last_err = None;
    for attempt in 0..3 {
        let result = client.get_json_ex(
            url,
            &[
                ("Referer", SKILLS_PAGE_URL),
                ("Cookie", cookie_header),
                ("X-Vid", vid),
                ("X-Skey", access),
            ],
            true,
            false,
        );
        match result {
            Ok((value, sets)) => {
                for set in sets {
                    merge_set_cookie_into(cookies, &set);
                }
                return Ok(value);
            }
            Err(err) => {
                let msg = err.to_string();
                let retryable = msg.to_ascii_lowercase().contains("http 401");
                last_err = Some(err);
                if !retryable || attempt == 2 {
                    break;
                }
                eprintln!("tv6-weread: {stage} HTTP 401, retry {}", attempt + 1);
                thread::sleep(Duration::from_millis(500));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| format!("{stage} failed").into()))
}

/// Classify an error for logs and status text. No secrets.
pub fn classify_login_error(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if let Some(code) = lower.split("http ").nth(1) {
        let code = code
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .map(|b| b as char)
            .collect::<String>();
        if !code.is_empty() {
            return format!("HTTP {code}");
        }
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "timeout".into();
    }
    if lower.contains("api key") || lower.contains("apikey") || lower.contains("skill") {
        return "missing_api_key".into();
    }
    if lower.contains("missing account credentials") {
        return "missing_credentials".into();
    }
    if lower.contains("expired") {
        return "expired".into();
    }
    if lower.contains("connection") || lower.contains("network") || lower.contains("dns") {
        return "network".into();
    }
    if lower.contains("invalid json") {
        return "invalid_json".into();
    }
    "other".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interpret_waiting_and_success() {
        assert_eq!(
            interpret_poll(&json!({"succeed": false, "logicCode": "WAITING"})),
            LoginEvent::Waiting
        );
        assert_eq!(
            interpret_poll(&json!({"succeed": true, "webLoginVid": "1"})),
            LoginEvent::Succeeded { name: String::new() }
        );
        assert_eq!(
            interpret_poll(&json!({"succeed": false, "logicCode": "NEED_OTP"})),
            LoginEvent::NeedOtp
        );
    }

    #[test]
    fn json_text_accepts_number_or_string() {
        assert_eq!(json_text(Some(&json!("900000"))), "900000");
        assert_eq!(json_text(Some(&json!(900000))), "900000");
        assert_eq!(json_text(Some(&json!(null))), "");
        // Production login payloads often use a numeric webLoginVid.
        // `.as_str()` would miss it and fail complete_login.
        let numeric = json!({"webLoginVid": 900000, "accessToken": "tok"});
        assert!(numeric.get("webLoginVid").and_then(|v| v.as_str()).is_none());
        assert_eq!(json_text(numeric.get("webLoginVid")), "900000");
        assert_eq!(json_text(numeric.get("accessToken")), "tok");
    }
}
