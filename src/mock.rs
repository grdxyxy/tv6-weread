//! In-process WeRead mock HTTP server for host tests and UI preview.
//!
//! Models the contracts used by weread.koplugin's `scripts/mock_weread.py`,
//! plus QR login routes so the standalone client can complete the main path
//! without a real WeChat account.

use crate::content::encode_shards;
use crate::protocol::{e_hash, SKILL_VERSION};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const BOOK_ID: &str = "900001";

/// Subset of a real WeRead chapter stylesheet (class names only).
const MOCK_BOOK_CSS: &str = r#"
.secondTitle, .secondTitle1 {
    font-size: 1.3em;
    font-weight: normal;
    text-indent: 0;
    text-align: center;
    margin: 0.8em 0 1em 0;
}
.content { font-size: 1em; text-indent: 2em; text-align: justify; }
.quotation { font-size: 1em; text-indent: 2em; text-align: justify; font-family: "楷体", KaiTi; }
.quotation-right { font-family: "楷体"; text-align: right; text-indent: 0; }
.content-center { text-align: center; text-indent: 0; }
.bold { font-weight: bold; }
"#;


#[derive(Debug)]
pub struct MockState {
    pub polls: u32,
    pub polls_before_success: u32,
    pub progress: HashMap<String, Value>,
    pub require_otp: bool,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            polls: 0,
            polls_before_success: 2,
            progress: HashMap::new(),
            require_otp: false,
        }
    }
}

pub fn books() -> Vec<Value> {
    (0..4)
        .map(|i| {
            json!({
                "bookId": format!("{}", 900001 + i),
                "title": if i == 0 { "山谷来信 · 离线测试".into() } else { format!("合成读物 {i:02}") },
                "author": "测试作者",
                "cover": format!("https://weread.qq.com/mock/cover/{}.png", 900001 + i),
                "category": "文学",
                "intro": "自写合成内容，用于视界 Alpine 独立客户端测试。",
                "wordCount": 12000,
                "totalChapter": 6,
                "finishReading": 0,
                "readUpdateTime": 1700000000u64 + i
            })
        })
        .collect()
}

pub fn chapters() -> Vec<Value> {
    ["启程", "雨中的小站", "山间来信", "海边的夜晚", "重逢", "归途"]
        .iter()
        .enumerate()
        .map(|(i, title)| {
            json!({
                "chapterUid": i + 1,
                "chapterIdx": i + 1,
                "title": format!("第{}章 {}", i + 1, title),
                "level": 1,
                "wordCount": 1800
            })
        })
        .collect()
}

pub fn chapter_html(uid: usize) -> String {
    let titles = chapters();
    let heading = titles
        .get(uid.saturating_sub(1))
        .and_then(|c| c.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("章节");
    let quote = "窗外的风穿过树梢，带来远处山谷的回声。";
    let paras: String = (1..=18)
        .map(|i| {
            format!(
                "<p class=\"content\">{quote}这是第{uid}章的第{i}段。我们沿着小路慢慢前行，记下沿途的灯光、溪水和陌生人的问候。每一次翻页，都能看见新的文字。</p>"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "<html><head><title>{heading}</title><style>.wr-mock-css-token {{ font-size: 99px; color: #f00; }}</style></head><body><h2 class=\"secondTitle\">{heading}</h2><p class=\"quotation\">诗曰：</p><p class=\"quotation\">{quote}</p>\n{paras}</body></html>"
    )
}

fn default_progress() -> Value {
    json!({
        "chapterUid": 1,
        "chapterIdx": 1,
        "chapterOffset": 0,
        "progress": 0,
        "summary": ""
    })
}

#[derive(Clone)]
pub struct MockServer {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<MockState>>,
}

impl MockServer {
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(false)?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(MockState::default()));
        let state_clone = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => {
                        let st = state_clone.clone();
                        thread::spawn(move || {
                            if let Err(e) = handle_client(s, st) {
                                eprintln!("tv6-weread mock: {e}");
                            }
                        });
                    }
                    Err(_) => break,
                }
            }
        });
        // Give the thread a moment to listen.
        thread::sleep(Duration::from_millis(20));
        Ok(Self { addr, state })
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn handle_client(mut stream: TcpStream, state: Arc<Mutex<MockState>>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_headers_end(&buf) {
            let header = std::str::from_utf8(&buf[..pos])
                .unwrap_or("")
                .to_string();
            let mut content_length = 0usize;
            for line in header.lines() {
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let body_start = pos + 4;
            while buf.len() < body_start + content_length {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = buf[body_start..buf.len().min(body_start + content_length)].to_vec();
            let (status, content_type, payload) = route(&header, &body, &state);
            let response = format!(
                "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reason(status),
                payload.len()
            );
            stream.write_all(response.as_bytes())?;
            stream.write_all(&payload)?;
            break;
        }
        if buf.len() > 1024 * 1024 {
            break;
        }
    }
    Ok(())
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        501 => "Not Implemented",
        _ => "Error",
    }
}

fn route(header: &str, body: &[u8], state: &Arc<Mutex<MockState>>) -> (u16, &'static str, Vec<u8>) {
    let first = header.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let (path, query) = split_target(target);

    if path == "/health" && method == "GET" {
        return json_reply(200, json!({"service": "weread-mock"}));
    }

    let mut url_path = path.to_string();
    let mut url_query = query.to_string();
    let mut host = "weread.qq.com".to_string();
    if path == "/__proxy" {
        if let Some(raw) = query_param(&query, "url") {
            if let Some((h, p, q)) = parse_weread_url(&raw) {
                host = h;
                url_path = p;
                url_query = q;
            }
        }
    }

    let data: Value = if !body.is_empty() {
        serde_json::from_slice(body).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    if method == "GET" && is_mock_cover_path(&url_path) {
        let seed = mock_cover_seed(&url_path);
        let payload = crate::cover::synthesize_cover_png(seed);
        return (200, "image/png", payload);
    }

    match dispatch(method, &host, &url_path, &url_query, &data, state) {
        Ok((code, val)) => {
            if let Value::String(s) = val {
                if s.starts_with('<') || s.chars().all(|c| c.is_ascii_hexdigit()) || s.len() > 32 {
                    // HTML or shard text
                    let ctype = if s.starts_with('<') {
                        "text/html; charset=utf-8"
                    } else {
                        "text/plain; charset=utf-8"
                    };
                    (code, ctype, s.into_bytes())
                } else {
                    json_reply(code, Value::String(s))
                }
            } else {
                json_reply(code, val)
            }
        }
        Err(msg) => json_reply(400, json!({"errcode": -1, "errmsg": msg})),
    }
}

fn json_reply(code: u16, value: Value) -> (u16, &'static str, Vec<u8>) {
    (
        code,
        "application/json; charset=utf-8",
        serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
    )
}

fn split_target(target: &str) -> (&str, &str) {
    if let Some((p, q)) = target.split_once('?') {
        (p, q)
    } else {
        (target, "")
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for part in query.split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("00");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
            i += 3;
        } else if b[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}


fn is_mock_cover_path(path: &str) -> bool {
    path == "/mock/cover.png" || path.starts_with("/mock/cover/")
}

fn mock_cover_seed(path: &str) -> u8 {
    path.bytes().fold(1u8, |acc, b| acc.wrapping_mul(31).wrapping_add(b))
}

fn parse_weread_url(url: &str) -> Option<(String, String, String)> {
    let url = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let (host, rest) = url.split_once('/')?;
    let rest = format!("/{rest}");
    let (path, query) = split_target(&rest);
    Some((host.to_string(), path.to_string(), query.to_string()))
}

fn dispatch(
    method: &str,
    _host: &str,
    path: &str,
    query: &str,
    data: &Value,
    state: &Arc<Mutex<MockState>>,
) -> Result<(u16, Value), String> {
    if path == "/r/weread-skills" && method == "GET" {
        return Ok((200, Value::String("<html>skills</html>".into())));
    }
    if path == "/api/auth/getLoginUid" && method == "GET" {
        return Ok((200, json!({"uid": "mock-uid-tv6"})));
    }
    if path == "/api/auth/getLoginInfo" && method == "GET" {
        let otp = query_param(query, "otp").unwrap_or_default();
        let mut st = state.lock().unwrap();
        st.polls += 1;
        if st.require_otp && otp.is_empty() {
            return Ok((200, json!({"succeed": false, "logicCode": "NEED_OTP"})));
        }
        if st.require_otp && otp != "1234" {
            return Ok((200, json!({"succeed": false, "logicCode": "OTP_NOT_MATCH"})));
        }
        if st.polls < st.polls_before_success && otp.is_empty() {
            // The real API long-polls; the standalone client treats an empty
            // logicCode with succeed=false as "still waiting" in mock mode.
            return Ok((200, json!({"succeed": false, "logicCode": "WAITING"})));
        }
        return Ok((
            200,
            json!({
                "succeed": true,
                "webLoginVid": 900000,
                "accessToken": "mock-access-token",
                "refreshToken": "mock-refresh-token"
            }),
        ));
    }
    if path == "/api/userInfo" && method == "GET" {
        return Ok((200, json!({"name": "Mock", "userVid": "900000"})));
    }
    if path.starts_with("/api/skills/apikeyGet") && method == "GET" {
        return Ok((200, json!({"apikey": "mock-api-key"})));
    }
    if path == "/web/login/renewal" && method == "POST" {
        return Ok((200, json!({"succ": 1})));
    }

    if path == "/api/agent/gateway" && method == "POST" {
        let api = data.get("api_name").and_then(|v| v.as_str()).unwrap_or("");
        let skill = data
            .get("skill_version")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if skill.is_empty() {
            return Err("skill_version required".into());
        }
        let _ = SKILL_VERSION;
        match api {
            "/shelf/sync" => return Ok((200, json!({"books": books(), "archive": [], "albums": []}))),
            "/book/info" => {
                let id = data.get("bookId").and_then(|v| v.as_str()).unwrap_or("");
                let book = books()
                    .into_iter()
                    .find(|b| b["bookId"] == id)
                    .ok_or_else(|| "unknown book".to_string())?;
                return Ok((200, book));
            }
            "/book/getprogress" => {
                let id = data.get("bookId").and_then(|v| v.as_str()).unwrap_or(BOOK_ID);
                return Ok((200, current_progress(state, id)));
            }
            "/store/search" => {
                let kw = data.get("keyword").and_then(|v| v.as_str()).unwrap_or("");
                let found: Vec<Value> = books()
                    .into_iter()
                    .filter(|b| b["title"].as_str().unwrap_or("").contains(kw))
                    .map(|b| json!({"bookInfo": b}))
                    .collect();
                return Ok((200, json!({"results": [{"books": found}]})));
            }
            _ => return Err(format!("gateway {api} not implemented")),
        }
    }

    if path.starts_with("/web/reader/") && method == "GET" {
        let tail = path.rsplit('/').next().unwrap_or("");
        let mut enc = tail.split('k');
        let book_h = enc.next().unwrap_or("");
        let book = books()
            .into_iter()
            .find(|b| e_hash(b["bookId"].as_str().unwrap_or("")) == book_h)
            .ok_or_else(|| "unknown reader book".to_string())?;
        let book_id = book["bookId"].as_str().unwrap_or(BOOK_ID).to_string();
        let chapter = chapters().into_iter().next().unwrap();
        let prog = current_progress(state, &book_id);
        let state_json = json!({
            "reader": {
                "bookInfo": book,
                "psvts": "mock-session",
                "pclts": "mock-clock",
                "token": "mock-token",
                "currentChapter": chapter,
                "progress": prog
            }
        });
        let html = format!(
            "<script>window.__INITIAL_STATE__={};(function(){{}})();</script>",
            state_json
        );
        return Ok((200, Value::String(html)));
    }

    if path == "/web/book/chapterInfos" && method == "POST" {
        let ids = data
            .get("bookIds")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "missing bookIds".to_string())?;
        let data: Vec<Value> = ids
            .iter()
            .map(|id| json!({"bookId": id, "format": "epub", "updated": chapters()}))
            .collect();
        return Ok((200, json!({"data": data})));
    }

    if path.starts_with("/web/book/chapter/") && method == "POST" {
        let part = path.rsplit('/').next().unwrap_or("");
        let c = data.get("c").and_then(|v| v.as_str()).unwrap_or("");
        let uid = chapters()
            .into_iter()
            .find(|ch| e_hash(&ch["chapterUid"].to_string().trim_matches('"').replace('"', "")) == c
                || e_hash(&ch["chapterUid"].as_i64().unwrap_or(0).to_string()) == c)
            .and_then(|ch| ch["chapterUid"].as_i64())
            .ok_or_else(|| "unknown chapter".to_string())? as usize;
        if part == "e_2" {
            let shards = encode_shards(MOCK_BOOK_CSS, 1);
            return Ok((200, Value::String(shards[0].clone())));
        }
        if matches!(part, "e_0" | "e_1" | "e_3") {
            let shards = encode_shards(&chapter_html(uid), 3);
            let idx = ["e_0", "e_1", "e_3"]
                .iter()
                .position(|p| *p == part)
                .unwrap();
            return Ok((200, Value::String(shards[idx].clone())));
        }
        return Err("unknown shard".into());
    }

    if path == "/web/book/getProgress" && method == "GET" {
        let id = query_param(query, "bookId").unwrap_or_else(|| BOOK_ID.into());
        return Ok((200, current_progress(state, &id)));
    }

    if path == "/web/book/read" && method == "POST" {
        let b = data.get("b").and_then(|v| v.as_str()).unwrap_or("");
        let c = data.get("c").and_then(|v| v.as_str()).unwrap_or("");
        let book_id = books()
            .into_iter()
            .find(|book| e_hash(book["bookId"].as_str().unwrap_or("")) == b)
            .and_then(|book| book["bookId"].as_str().map(|s| s.to_string()))
            .ok_or_else(|| "unknown book".to_string())?;
        let uid = chapters()
            .into_iter()
            .find(|ch| e_hash(&ch["chapterUid"].as_i64().unwrap_or(0).to_string()) == c)
            .and_then(|ch| ch["chapterUid"].as_i64())
            .unwrap_or(1);
        let entry = json!({
            "chapterUid": uid,
            "chapterIdx": data.get("ci").and_then(|v| v.as_i64()).unwrap_or(uid),
            "chapterOffset": data.get("co").and_then(|v| v.as_i64()).unwrap_or(0),
            "progress": data.get("pr").and_then(|v| v.as_i64()).unwrap_or(0),
            "summary": data.get("sm").and_then(|v| v.as_str()).unwrap_or("")
        });
        state.lock().unwrap().progress.insert(book_id, entry);
        return Ok((200, json!({"succ": 1})));
    }

    Err(format!("route {method} {path} not implemented"))
}

fn current_progress(state: &Arc<Mutex<MockState>>, book_id: &str) -> Value {
    let st = state.lock().unwrap();
    json!({
        "book": st.progress.get(book_id).cloned().unwrap_or_else(default_progress)
    })
}
