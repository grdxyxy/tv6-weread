//! WeRead protocol helpers, ported from weread.koplugin `weread/lib/protocol.lua`
//! (v1.7.1). Not a verbatim copy.

use md5::{Digest, Md5};
use sha2::Sha256;
use std::collections::BTreeMap;

/// Browser User-Agent used by the reference plugin.
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36 Edg/135.0.0.0";

/// Fallback Web reader token used when the reader HTML has none.
pub const DEFAULT_READER_TOKEN: &str = "3c5c8717f3daf09iop3423zafeqoi";

/// Official skill version sent with gateway requests (from the plugin source).
pub const SKILL_VERSION: &str = "1.0.5";

pub const BASE_URL: &str = "https://weread.qq.com";
pub const GATEWAY_URL: &str = "https://i.weread.qq.com/api/agent/gateway";
pub const SKILLS_PAGE_URL: &str = "https://weread.qq.com/r/weread-skills";
pub const LOGIN_UID_URL: &str = "https://weread.qq.com/api/auth/getLoginUid";
pub const LOGIN_INFO_URL: &str = "https://weread.qq.com/api/auth/getLoginInfo";
pub const USER_INFO_URL: &str = "https://weread.qq.com/api/userInfo";
pub const API_KEY_URL: &str = "https://weread.qq.com/api/skills/apikeyGet?only_show=1";
pub const RENEWAL_URL: &str = "https://weread.qq.com/web/login/renewal";
pub const CHAPTER_INFOS_URL: &str = "https://weread.qq.com/web/book/chapterInfos";
pub const WEB_PROGRESS_URL: &str = "https://weread.qq.com/web/book/getProgress";
pub const WEB_READ_URL: &str = "https://weread.qq.com/web/book/read";

/// Hex MD5 of `data`.
pub fn md5_hex(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// JavaScript-like string spelling used in signed query strings.
pub fn js_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Bool(true) => "true".into(),
        serde_json::Value::Bool(false) => "false".into(),
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// encodeURIComponent-style encoding (RFC 3986 unreserved set).
pub fn urlencode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Sorted `k=v` query, skipping the `s` signature field.
pub fn sorted_query(params: &BTreeMap<String, serde_json::Value>) -> String {
    let mut parts = Vec::new();
    for (key, value) in params {
        if key == "s" {
            continue;
        }
        parts.push(format!("{}={}", key, urlencode(&js_string(value))));
    }
    parts.join("&")
}

/// WeRead Web request signature (`weread_sign` / `WeRead.sign`).
pub fn sign(query: &str) -> String {
    let bytes = query.as_bytes();
    let length = bytes.len();
    let mut a: u32 = 0x1505_1505;
    let mut b: u32 = a;
    let mut i = length;
    while i > 1 {
        let shift_a = ((length - i + 1) % 30) as u32;
        let shift_b = ((i - 1) % 30) as u32;
        a = (a ^ (bytes[i - 1] as u32).wrapping_shl(shift_a)) & 0x7fff_ffff;
        b = (b ^ (bytes[i - 2] as u32).wrapping_shl(shift_b)) & 0x7fff_ffff;
        i -= 2;
    }
    format!("{:x}", (a as u64) + (b as u64))
}

/// WeRead `_e(value)` identifier used in reader URLs and chapter requests.
pub fn e_hash(value: &str) -> String {
    let s = value;
    let h = md5_hex(s.as_bytes());
    let mut result = h[..3].to_string();
    let mut chunks: Vec<String> = Vec::new();
    let type_flag;
    if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) {
        type_flag = "3";
        let mut i = 0;
        while i < s.len() {
            let part = &s[i..s.len().min(i + 9)];
            let num: u64 = part.parse().unwrap_or(0);
            chunks.push(format!("{num:x}"));
            i += 9;
        }
    } else {
        type_flag = "4";
        let mut hex = String::new();
        for ch in s.chars() {
            hex.push_str(&format!("{:x}", ch as u32));
        }
        chunks.push(hex);
    }
    result.push_str(type_flag);
    result.push('2');
    result.push_str(&h[h.len().saturating_sub(2)..]);
    for (i, chunk) in chunks.iter().enumerate() {
        result.push_str(&format!("{:02x}", chunk.len()));
        result.push_str(chunk);
        if i + 1 < chunks.len() {
            result.push('g');
        }
    }
    if result.len() < 20 {
        let need = 20 - result.len();
        result.push_str(&h[..need.min(h.len())]);
    }
    result.push_str(&md5_hex(result.as_bytes())[..3]);
    result
}

/// Deterministic Web `appId` from a User-Agent (`WeRead.web_app_id`).
pub fn web_app_id(user_agent: &str) -> String {
    let prefix: String = user_agent
        .split_whitespace()
        .take(12)
        .map(|part| ((part.len() % 10) as u8 + b'0') as char)
        .collect();
    let mut hash: u32 = 0;
    for b in user_agent.bytes() {
        hash = (0x83u32.wrapping_mul(hash).wrapping_add(b as u32)) & 0x7fff_ffff;
    }
    format!("wb{prefix}h{hash}")
}

/// Reader HTML URL.
pub fn reader_url(book_id: &str, chapter_uid: Option<&str>) -> String {
    let mut url = format!("{BASE_URL}/web/reader/{}", e_hash(book_id));
    if let Some(uid) = chapter_uid {
        url.push('k');
        url.push_str(&e_hash(uid));
    }
    url
}

/// QR confirm URL shown on the e-ink panel.
pub fn qr_confirm_url(uid: &str) -> String {
    format!("{BASE_URL}/web/confirm?uid={}", urlencode(uid))
}

/// UTF-8-safe prefix of at most `max_chars` scalar values.
pub fn utf8_substr(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

pub fn is_mp_book(book_id: &str) -> bool {
    book_id.starts_with("MP_WXS_")
}

/// Insert `s` after signing the current parameter map.
pub fn sign_params(params: &mut BTreeMap<String, serde_json::Value>) {
    let query = sorted_query(params);
    params.insert("s".into(), serde_json::Value::String(sign(&query)));
}

/// Parameters for `/web/book/chapter/e_*` or `t_*`.
pub fn make_content_params(
    book_id: &str,
    chapter_uid: &str,
    psvts: &str,
    ct: i64,
    r_squared: u64,
    style: bool,
) -> BTreeMap<String, serde_json::Value> {
    let mut ct = ct;
    if e_hash(&ct.to_string()) == psvts {
        ct += 1;
    }
    let mut params = BTreeMap::new();
    params.insert("b".into(), e_hash(book_id).into());
    params.insert("c".into(), e_hash(chapter_uid).into());
    params.insert("r".into(), r_squared.to_string().into());
    params.insert("ct".into(), ct.to_string().into());
    params.insert("ps".into(), psvts.into());
    params.insert("pc".into(), e_hash(&ct.to_string()).into());
    params.insert("sc".into(), 1.into());
    params.insert("prevChapter".into(), false.into());
    params.insert("st".into(), if style { 1 } else { 0 }.into());
    sign_params(&mut params);
    params
}

fn read_position_payload(
    book_id: &str,
    chapter_uid: Option<&str>,
    chapter_idx: i64,
    chapter_offset: i64,
    summary: &str,
    progress: i64,
    now: i64,
    psvts: &str,
    pclts: Option<&str>,
    user_agent: &str,
) -> BTreeMap<String, serde_json::Value> {
    let pc = match pclts {
        Some(v) if !v.is_empty() && v != "0" => v.to_string(),
        _ => e_hash(&now.to_string()),
    };
    let progress = progress.clamp(0, 100);
    let mut params = BTreeMap::new();
    params.insert("appId".into(), web_app_id(user_agent).into());
    params.insert("b".into(), e_hash(book_id).into());
    params.insert(
        "c".into(),
        e_hash(chapter_uid.unwrap_or("0")).into(),
    );
    params.insert("ci".into(), chapter_idx.into());
    params.insert("co".into(), chapter_offset.max(0).into());
    params.insert("sm".into(), utf8_substr(summary, 20).into());
    params.insert("pr".into(), progress.into());
    params.insert("ct".into(), now.into());
    params.insert("ps".into(), psvts.into());
    params.insert("pc".into(), pc.into());
    params
}

/// Payload posted when opening a book (`make_enter_read_payload`).
pub fn make_enter_read_payload(
    book_id: &str,
    chapter_uid: Option<&str>,
    chapter_idx: i64,
    chapter_offset: i64,
    summary: &str,
    progress: i64,
    now: i64,
    psvts: &str,
    pclts: Option<&str>,
    user_agent: &str,
) -> BTreeMap<String, serde_json::Value> {
    let mut params = read_position_payload(
        book_id,
        chapter_uid,
        chapter_idx,
        chapter_offset,
        summary,
        progress,
        now,
        psvts,
        pclts,
        user_agent,
    );
    sign_params(&mut params);
    params
}

/// Payload posted while reading (`make_read_payload`), including elapsed time.
pub fn make_read_payload(
    book_id: &str,
    chapter_uid: Option<&str>,
    chapter_idx: i64,
    chapter_offset: i64,
    summary: &str,
    progress: i64,
    now: i64,
    psvts: &str,
    pclts: Option<&str>,
    user_agent: &str,
    elapsed_seconds: i64,
    ts_ms: u64,
    rn: u64,
    token: Option<&str>,
) -> BTreeMap<String, serde_json::Value> {
    let mut params = read_position_payload(
        book_id,
        chapter_uid,
        chapter_idx,
        chapter_offset,
        summary,
        progress,
        now,
        psvts,
        pclts,
        user_agent,
    );
    let token = token
        .filter(|t| !t.is_empty())
        .unwrap_or(DEFAULT_READER_TOKEN);
    params.insert("rt".into(), elapsed_seconds.max(0).into());
    params.insert("ts".into(), ts_ms.into());
    params.insert("rn".into(), rn.into());
    let sg = sha256_hex(format!("{ts_ms}{rn}{token}").as_bytes());
    params.insert("sg".into(), sg.into());
    sign_params(&mut params);
    params
}

pub fn params_to_json(params: &BTreeMap<String, serde_json::Value>) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (k, v) in params {
        map.insert(k.clone(), v.clone());
    }
    serde_json::Value::Object(map)
}

/// Treat gateway/web `succ` as success (true or 1).
pub fn is_success_response(value: &serde_json::Value) -> bool {
    match value.get("succ") {
        Some(serde_json::Value::Bool(true)) => true,
        Some(serde_json::Value::Number(n)) => n.as_i64() == Some(1),
        Some(serde_json::Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e_hash_matches_plugin_examples() {
        assert_eq!(e_hash("43208843"), "c9c321c07293508bc9c79df");
        assert_eq!(e_hash("2"), "c81322c012c81e728d9d180");
        assert_eq!(e_hash("119"), "07e323f027707e1cd7dc674");
    }

    #[test]
    fn web_app_id_matches_documented_edge_ua() {
        assert_eq!(web_app_id(USER_AGENT), "wb115321887466h529830856");
    }

    #[test]
    fn sign_is_stable_and_lowercase_hex() {
        let mut params = BTreeMap::new();
        params.insert("b".into(), e_hash("43208843").into());
        params.insert("c".into(), e_hash("2").into());
        params.insert("ct".into(), "1700000000".into());
        params.insert("pc".into(), e_hash("1700000000").into());
        params.insert("prevChapter".into(), false.into());
        params.insert("ps".into(), "mock-session".into());
        params.insert("r".into(), "4".into());
        params.insert("sc".into(), 1.into());
        params.insert("st".into(), 0.into());
        let query = sorted_query(&params);
        assert!(query.starts_with("b="));
        assert!(query.contains("prevChapter=false"));
        assert!(!query.split('&').any(|part| part.starts_with("s=")));
        let sig = sign(&query);
        assert!(!sig.is_empty());
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(sig, sig.to_lowercase());
        // Signing twice must not change the parameter set besides `s`.
        sign_params(&mut params);
        let first = params.get("s").cloned();
        sign_params(&mut params);
        assert_eq!(first, params.get("s").cloned());
    }

    #[test]
    fn urlencode_and_reader_url() {
        assert_eq!(urlencode("a b"), "a%20b");
        assert_eq!(urlencode("微信"), "%E5%BE%AE%E4%BF%A1");
        let url = reader_url("43208843", Some("2"));
        assert!(url.contains(&e_hash("43208843")));
        assert!(url.contains(&format!("k{}", e_hash("2"))));
        assert_eq!(
            qr_confirm_url("abc def"),
            "https://weread.qq.com/web/confirm?uid=abc%20def"
        );
    }

    #[test]
    fn utf8_substr_does_not_split_characters() {
        assert_eq!(utf8_substr("山谷来信测试", 2), "山谷");
        assert_eq!(utf8_substr("a", 20), "a");
    }

    #[test]
    fn content_params_use_st_zero_for_xhtml_and_one_for_css() {
        let xhtml = make_content_params("900001", "1", "mock-session", 1700000000, 4, false);
        assert_eq!(xhtml.get("st").and_then(|v| v.as_i64()), Some(0));
        assert_eq!(xhtml.get("sc").and_then(|v| v.as_i64()), Some(1));
        let css = make_content_params("900001", "1", "mock-session", 1700000000, 4, true);
        assert_eq!(css.get("st").and_then(|v| v.as_i64()), Some(1));
        // The flag is part of the signed body, so the signatures must differ.
        assert_ne!(xhtml.get("s"), css.get("s"));
    }

    #[test]
    fn read_payload_includes_signature_and_sg() {
        let payload = make_read_payload(
            "900001",
            Some("1"),
            1,
            10,
            "窗外的风穿过树梢，带来远处山谷的回声。一",
            12,
            1_700_000_000,
            "mock-session",
            Some("mock-clock"),
            USER_AGENT,
            30,
            1_700_000_000_123,
            7,
            None,
        );
        assert_eq!(payload.get("rt").and_then(|v| v.as_i64()), Some(30));
        assert!(payload.get("s").and_then(|v| v.as_str()).is_some());
        let token = DEFAULT_READER_TOKEN;
        let expect = sha256_hex(format!("{}{}{}", 1_700_000_000_123u64, 7, token).as_bytes());
        assert_eq!(payload.get("sg").and_then(|v| v.as_str()), Some(expect.as_str()));
        assert_eq!(payload.get("sm").and_then(|v| v.as_str()).unwrap().chars().count(), 20);
    }
}
