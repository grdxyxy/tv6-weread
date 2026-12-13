//! Chapter shard decoding and HTML/text extraction.
//!
//! Follows weread.koplugin `weread/lib/content.lua` and
//! `weread/lib/reader_state.lua` (v1.7.1).

use crate::protocol::md5_hex;
use base64::Engine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderState {
    pub book_id: Option<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub psvts: Option<String>,
    pub pclts: Option<String>,
    pub token: Option<String>,
    pub chapter_uid: Option<String>,
    pub chapter_idx: Option<i64>,
    pub chapter_offset: Option<i64>,
    pub progress: Option<i64>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter {
    pub chapter_uid: String,
    pub chapter_idx: i64,
    pub title: String,
    pub word_count: i64,
    pub level: i64,
    pub paid: bool,
}

fn checked_body(response_text: &str) -> Result<String, String> {
    if response_text.len() <= 32 {
        return Ok(String::new());
    }
    let expected = response_text[..32].to_ascii_uppercase();
    let body = &response_text[32..];
    let actual = md5_hex(body.as_bytes()).to_ascii_uppercase();
    if actual != expected {
        return Err("Shard MD5 mismatch".into());
    }
    Ok(body.to_string())
}

/// Positions used to reverse WeRead's character swaps (0-based).
pub fn swap_positions(encoded: &str) -> Vec<usize> {
    let length = encoded.len();
    if length < 4 {
        return Vec::new();
    }
    if length < 11 {
        return vec![0, 2];
    }
    let n = 4.min((length + 9) / 10);
    let bytes = encoded.as_bytes();
    let mut tmp = String::new();
    for i in (length - n..length).rev() {
        let bin = format!("{:b}", bytes[i]);
        let value = u64::from_str_radix(&bin, 4).unwrap_or(0);
        tmp.push_str(&value.to_string());
    }
    let m = length - n - 2;
    if m == 0 {
        return Vec::new();
    }
    let step = m.to_string().len();
    let mut result = Vec::new();
    let mut i = 0;
    let tmp_bytes = tmp.as_bytes();
    while result.len() < 10 && i + step < tmp_bytes.len() {
        let first = std::str::from_utf8(&tmp_bytes[i..i + step])
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0)
            % m;
        result.push(first);
        let end2 = (i + 1 + step).min(tmp_bytes.len());
        if i + 1 < tmp_bytes.len() {
            let second = std::str::from_utf8(&tmp_bytes[i + 1..end2])
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0)
                % m;
            result.push(second);
        }
        i += step;
    }
    result
}

fn reverse_swaps(encoded: &str, positions: &[usize]) -> String {
    let chars: Vec<u8> = encoded.as_bytes().to_vec();
    let len = chars.len();
    let mut i = positions.len();
    while i >= 2 {
        i -= 2;
        for k in [1usize, 0] {
            let left = positions[i] + k;
            let right = positions[i + 1] + k; // wait, plugin uses positions[i] and positions[i-1]
            // In Python: for i in range(len-1, -1, -2): left=positions[i]+k, right=positions[i-1]+k
            let _ = (left, right);
        }
        let _ = len;
        break;
    }
    // Correct loop matching Python reverse_swaps:
    let mut chars: Vec<u8> = encoded.as_bytes().to_vec();
    let mut idx = positions.len();
    while idx >= 2 {
        // Python: i starts at len-1 (last index), steps -2; left=positions[i]+k, right=positions[i-1]+k
        let i = idx - 1;
        for k in [1usize, 0] {
            let left = positions[i] + k;
            let right = positions[i - 1] + k;
            if left < chars.len() && right < chars.len() {
                chars.swap(left, right);
            }
        }
        idx -= 2;
    }
    String::from_utf8_lossy(&chars).into_owned()
}

fn base64_decode(data: &str) -> Result<Vec<u8>, String> {
    let mut s = data.replace('-', "+").replace('_', "/");
    let pad = s.len() % 4;
    if pad > 0 {
        s.push_str(&"=".repeat(4 - pad));
    }
    base64::engine::general_purpose::STANDARD
        .decode(s.as_bytes())
        .map_err(|e| format!("base64: {e}"))
}

fn repair_utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Decode one concatenated encoded body (after MD5 prefixes have been stripped).
pub fn decode_encoded_body(body: &str) -> Result<String, String> {
    if body.is_empty() {
        return Ok(String::new());
    }
    let encoded = &body[1.min(body.len())..];
    let restored = reverse_swaps(encoded, &swap_positions(encoded));
    let bytes = base64_decode(&restored)?;
    Ok(repair_utf8(&bytes))
}

/// Inverse of the decoder, used by the mock and tests.
pub fn encode_body(text: &str) -> String {
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text.as_bytes());
    let mut chars: Vec<u8> = encoded.into_bytes();
    let positions = swap_positions(std::str::from_utf8(&chars).unwrap_or(""));
    let mut i = 0;
    while i + 1 < positions.len() {
        for k in [0usize, 1] {
            let a = positions[i] + k;
            let b = positions[i + 1] + k;
            if a < chars.len() && b < chars.len() {
                chars.swap(a, b);
            }
        }
        i += 2;
    }
    let body = format!("0{}", String::from_utf8_lossy(&chars));
    body
}

pub fn shard_wrap(part: &str) -> String {
    format!("{}{part}", md5_hex(part.as_bytes()).to_ascii_uppercase())
}

/// Split encoded body into `count` MD5-prefixed shards (mock helper).
pub fn encode_shards(text: &str, count: usize) -> Vec<String> {
    let body = encode_body(text);
    let count = count.max(1);
    let len = body.len();
    (0..count)
        .map(|i| {
            let start = len * i / count;
            let end = len * (i + 1) / count;
            shard_wrap(&body[start..end])
        })
        .collect()
}

pub fn decode_content_shards(e0: &str, e1: &str, e3: &str) -> Result<String, String> {
    let body = format!(
        "{}{}{}",
        checked_body(e0)?,
        checked_body(e1)?,
        checked_body(e3)?
    );
    decode_encoded_body(&body)
}

pub fn decode_content_shard(e0: &str) -> Result<String, String> {
    decode_encoded_body(&checked_body(e0)?)
}

fn json_string<'a>(v: &'a serde_json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| {
        x.as_str()
            .map(|s| s.to_string())
            .or_else(|| x.as_i64().map(|n| n.to_string()))
    })
}

/// Pull `window.__INITIAL_STATE__` fields, with regex fallbacks.
pub fn extract_reader_state(html: &str) -> ReaderState {
    let mut state = ReaderState {
        book_id: None,
        title: None,
        author: None,
        psvts: None,
        pclts: None,
        token: None,
        chapter_uid: None,
        chapter_idx: None,
        chapter_offset: None,
        progress: None,
        summary: None,
    };
    if let Some(start) = html.find("window.__INITIAL_STATE__") {
        let rest = &html[start..];
        if let Some(eq) = rest.find('=') {
            let after = rest[eq + 1..].trim_start();
            if let Some(end) = after.find(";(function") {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&after[..end]) {
                    let reader = json.get("reader").cloned().unwrap_or(serde_json::Value::Null);
                    let book = reader.get("bookInfo").cloned().unwrap_or(serde_json::Value::Null);
                    state.book_id = json_string(&book, "bookId");
                    state.title = json_string(&book, "title");
                    state.author = json_string(&book, "author");
                    state.psvts = json_string(&reader, "psvts");
                    state.pclts = json_string(&reader, "pclts");
                    state.token = json_string(&reader, "token");
                    let current = reader
                        .get("currentChapter")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    state.chapter_uid = json_string(&current, "chapterUid");
                    state.chapter_idx = current.get("chapterIdx").and_then(|v| v.as_i64());
                    state.chapter_offset = current
                        .get("chapterOffset")
                        .and_then(|v| v.as_i64());
                    let progress = reader.get("progress").cloned().unwrap_or(serde_json::Value::Null);
                    let book_prog = progress
                        .get("book")
                        .cloned()
                        .unwrap_or(progress);
                    if state.chapter_uid.is_none() {
                        state.chapter_uid = json_string(&book_prog, "chapterUid");
                    }
                    if state.chapter_idx.is_none() {
                        state.chapter_idx = book_prog.get("chapterIdx").and_then(|v| v.as_i64());
                    }
                    if state.chapter_offset.is_none() {
                        state.chapter_offset =
                            book_prog.get("chapterOffset").and_then(|v| v.as_i64());
                    }
                    state.progress = book_prog.get("progress").and_then(|v| v.as_i64());
                    state.summary = json_string(&book_prog, "summary");
                }
            }
        }
    }
    state
}

pub fn normalize_chapters(payload: &serde_json::Value) -> Vec<Chapter> {
    let mut records = payload;
    if let Some(data) = payload.get("data") {
        records = data;
    }
    let list: Vec<serde_json::Value> = if records.is_array() {
        records.as_array().cloned().unwrap_or_default()
    } else if records.get("updated").is_some() || records.get("bookId").is_some() {
        vec![records.clone()]
    } else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for rec in list {
        let updated = rec
            .get("updated")
            .or_else(|| rec.get("chapters"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for ch in updated {
            let uid = json_string(&ch, "chapterUid").unwrap_or_default();
            if uid.is_empty() {
                continue;
            }
            let word = ch.get("wordCount").and_then(|v| v.as_i64()).unwrap_or(0);
            let title = json_string(&ch, "title").unwrap_or_default();
            // Skip empty cover placeholders when possible.
            if word <= 0 && title.is_empty() {
                continue;
            }
            out.push(Chapter {
                chapter_uid: uid,
                chapter_idx: ch.get("chapterIdx").and_then(|v| v.as_i64()).unwrap_or(0),
                title,
                word_count: word,
                level: ch.get("level").and_then(|v| v.as_i64()).unwrap_or(1),
                paid: ch
                    .get("paid")
                    .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)))
                    .unwrap_or(false),
            });
        }
    }
    out
}

fn decode_entity(entity: &str) -> String {
    match entity {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" | "#39" => "'".into(),
        "nbsp" => " ".into(),
        rest if rest.starts_with('#') => {
            let num = if rest.starts_with("#x") || rest.starts_with("#X") {
                u32::from_str_radix(&rest[2..], 16).ok()
            } else {
                rest[1..].parse().ok()
            };
            num.and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| format!("&{entity};"))
        }
        _ => format!("&{entity};"),
    }
}

pub(crate) fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        if let Some(end) = rest.find(';') {
            let ent = &rest[..end];
            out.push_str(&decode_entity(ent));
            rest = &rest[end + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

fn find_ignore_ascii_case(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let end = hay.len() - needle.len();
    let mut i = 0;
    while i <= end {
        if hay.is_char_boundary(i)
            && hay.as_bytes()[i..i + needle.len()].eq_ignore_ascii_case(needle.as_bytes())
        {
            return Some(i);
        }
        i += 1;
        while i <= end && !hay.is_char_boundary(i) {
            i += 1;
        }
    }
    None
}

fn find_open_tag(hay: &str, name: &str) -> Option<(usize, usize)> {
    let needle = format!("<{name}");
    let mut from = 0;
    while from < hay.len() {
        let Some(rel) = find_ignore_ascii_case(&hay[from..], &needle) else {
            return None;
        };
        let start = from + rel;
        let after = start + needle.len();
        let rest = &hay[after..];
        let next = rest.chars().next();
        if next
            .map(|c| c == '>' || c == '/' || c.is_ascii_whitespace())
            .unwrap_or(false)
        {
            return match rest.find('>') {
                Some(gt) => Some((start, after + gt + 1)),
                None => Some((start, hay.len())),
            };
        }
        from = after;
        if from == start {
            break;
        }
    }
    None
}

fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        rest = &rest[start + 4..];
        if let Some(end) = rest.find("-->") {
            rest = &rest[end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn strip_element_with_contents(input: &str, name: &str) -> String {
    let close = format!("</{name}>");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((start, open_end)) = find_open_tag(rest, name) {
        out.push_str(&rest[..start]);
        let after_open = &rest[open_end..];
        if let Some(rel) = find_ignore_ascii_case(after_open, &close) {
            rest = &after_open[rel + close.len()..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Inner HTML of every `<body>`, concatenated, matching plugin `body_fragment`.
fn body_inners(input: &str) -> Option<String> {
    let mut rest = input;
    let mut bodies = Vec::new();
    while let Some((_, open_end)) = find_open_tag(rest, "body") {
        let after = &rest[open_end..];
        if let Some(rel) = find_ignore_ascii_case(after, "</body>") {
            bodies.push(after[..rel].to_string());
            rest = &after[rel + 7..];
        } else {
            bodies.push(after.to_string());
            break;
        }
    }
    if bodies.is_empty() {
        None
    } else {
        Some(bodies.join("
"))
    }
}

/// Drop comments, `<style>`, and `<script>` (and their contents). Prefer `<body>`.
pub fn chapter_markup_for_text(input: &str) -> String {
    let mut s = strip_html_comments(input);
    s = strip_element_with_contents(&s, "style");
    s = strip_element_with_contents(&s, "script");
    body_inners(&s).unwrap_or(s)
}

/// True when a cached/decoded body is a stylesheet rather than chapter XHTML or TXT.
///
/// Requesting content shards with `st=1` (the e_2 stylesheet flag) returns the
/// shared CSS, which has no tags and must not be shown as reading text.
pub fn looks_like_stylesheet(body: &str) -> bool {
    let t = body.trim_start();
    if t.is_empty() || t.contains('<') {
        return false;
    }
    if t.starts_with('{') && t.contains("bookId") {
        return false;
    }
    let braces = t.bytes().filter(|&b| b == b'{').count();
    if braces < 2 {
        return false;
    }
    let decls = ["font-size", "line-height", "margin", "padding", "font-family", "color:"];
    let lower = t.to_ascii_lowercase();
    decls.iter().filter(|d| lower.contains(*d)).count() >= 2
}

/// Convert chapter XHTML or plain text into paragraphs for pagination.
pub fn html_to_paragraphs(input: &str) -> Vec<String> {
    let prepared = chapter_markup_for_text(input);
    let trimmed = prepared.trim();
    if !trimmed.contains('<') {
        return trimmed
            .split(|c| c == '\n' || c == '\r')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    let mut paragraphs = Vec::new();
    let mut current = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    let flush = |current: &mut String, paragraphs: &mut Vec<String>| {
        let text = unescape(current).trim().to_string();
        current.clear();
        if !text.is_empty() {
            paragraphs.push(text);
        }
    };
    for c in prepared.chars() {
        if in_tag {
            if c == '>' {
                in_tag = false;
                let name = tag
                    .trim()
                    .trim_start_matches('/')
                    .split(|ch: char| ch.is_whitespace() || ch == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let closing = tag.trim_start().starts_with('/');
                if matches!(name.as_str(), "p" | "h1" | "h2" | "h3" | "h4" | "li" | "div" | "br" | "tr")
                    && (closing || name == "br")
                {
                    flush(&mut current, &mut paragraphs);
                }
                tag.clear();
            } else {
                tag.push(c);
            }
        } else if c == '<' {
            in_tag = true;
            tag.clear();
        } else {
            current.push(c);
        }
    }
    flush(&mut current, &mut paragraphs);
    paragraphs
}

pub fn txt_to_paragraphs(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| line.trim_end_matches('\r').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Detect “e_0 returned JSON metadata” meaning the book is TXT format.
pub fn looks_like_txt_metadata(body: &str) -> bool {
    let t = body.trim_start();
    t.starts_with('{') && t.contains("bookId")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_roundtrip_chinese_html() {
        let html = "<h1>第1章 启程</h1><p>窗外的风穿过树梢，带来远处山谷的回声。这是第1章的第1段。</p>";
        let shards = encode_shards(html, 3);
        assert_eq!(shards.len(), 3);
        let decoded = decode_content_shards(&shards[0], &shards[1], &shards[2]).unwrap();
        assert_eq!(decoded, html);
    }

    #[test]
    fn css_single_shard_roundtrip() {
        let css = "p { line-height: 1.5; }";
        let shard = encode_shards(css, 1);
        assert_eq!(decode_content_shard(&shard[0]).unwrap(), css);
    }

    #[test]
    fn extract_reader_state_from_mock_html() {
        let html = r#"<script>window.__INITIAL_STATE__={"reader":{"bookInfo":{"bookId":"900001","title":"山谷来信","author":"测试作者"},"psvts":"mock-session","pclts":"mock-clock","currentChapter":{"chapterUid":1,"chapterIdx":1},"progress":{"book":{"chapterUid":1,"chapterIdx":1,"chapterOffset":0,"progress":0}}}};(function(){})();</script>"#;
        let state = extract_reader_state(html);
        assert_eq!(state.book_id.as_deref(), Some("900001"));
        assert_eq!(state.title.as_deref(), Some("山谷来信"));
        assert_eq!(state.psvts.as_deref(), Some("mock-session"));
        assert_eq!(state.pclts.as_deref(), Some("mock-clock"));
        assert_eq!(state.chapter_uid.as_deref(), Some("1"));
    }

    #[test]
    fn html_paragraphs_strip_tags() {
        let html = "<h1>第1章 启程</h1><p>第一段。</p><p>第二段&amp;继续。</p>";
        let paras = html_to_paragraphs(html);
        assert_eq!(paras, vec!["第1章 启程", "第一段。", "第二段&继续。"]);
    }

    #[test]
    fn html_paragraphs_drop_style_and_script() {
        let html = r#"<html><head><title>忽略标题</title>
<style type="text/css">
.wr-mock-css-token { font-size: 99px; color: #f00; }
p { line-height: 1.6; margin: 0; }
</style>
<script>window.__reader = true;</script>
</head><body>
<h1>第1章 启程</h1>
<p>第一段正文。</p>
<p>第二段继续。</p>
</body></html>"#;
        let paras = html_to_paragraphs(html);
        assert_eq!(
            paras,
            vec!["第1章 启程".to_string(), "第一段正文。".into(), "第二段继续。".into()]
        );
        let joined = paras.join("
");
        assert!(!joined.contains("wr-mock-css-token"));
        assert!(!joined.contains("font-size"));
        assert!(!joined.contains("line-height"));
        assert!(!joined.contains("window.__reader"));
        assert!(!joined.contains('{'));
        assert!(!joined.contains("忽略标题"));
    }

    #[test]
    fn styled_long_chapter_keeps_later_paragraphs() {
        let mut html = String::from("<html><head><style>");
        html.push_str(&"p{margin:0;line-height:1.6;}".repeat(80));
        html.push_str("</style></head><body>");
        for i in 1..=30 {
            html.push_str(&format!(
                "<p>合成段落编号{i:02}，用于确认正文不被样式表截断或挤掉。我们沿着小路慢慢前行，记下沿途的灯光、溪水和陌生人的问候，让这一段足够长以便跨页。</p>"
            ));
        }
        html.push_str("</body></html>");
        let paras = html_to_paragraphs(&html);
        assert_eq!(paras.len(), 30, "style must not count as paragraphs");
        assert!(paras[0].contains("编号01"));
        assert!(paras[29].contains("编号30"));
        assert!(paras.iter().all(|p| !p.contains("margin") && !p.contains("line-height")));
        let pages = crate::paginate::paginate_default(&paras);
        assert!(
            pages.len() >= 2,
            "long extracted chapter should span multiple pages, got {}",
            pages.len()
        );
        let last = pages.last().unwrap().lines.join("");
        assert!(
            last.contains("编号2") || last.contains("编号3"),
            "later pages should still contain late paragraphs"
        );
    }

    #[test]
    fn looks_like_stylesheet_detects_css_not_html_or_json() {
        assert!(looks_like_stylesheet(
            "html, body { margin: 0; }
p { line-height: 1.5; font-size: 16px; }
.a { color: #000; }"
        ));
        assert!(!looks_like_stylesheet(
            "<html><head><style>p{margin:0}</style></head><body><p>正文</p></body></html>"
        ));
        assert!(!looks_like_stylesheet(r#"{"bookId":"1","format":"txt"}"#));
        assert!(!looks_like_stylesheet("只是一段没有标签的纯文本。"));
    }

    #[test]
    fn normalize_chapter_catalog() {
        let payload = serde_json::json!({
            "data": [{"bookId": "900001", "updated": [
                {"chapterUid": 1, "chapterIdx": 1, "title": "启程", "wordCount": 1800, "level": 1}
            ]}]
        });
        let chapters = normalize_chapters(&payload);
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].title, "启程");
        assert_eq!(chapters[0].chapter_uid, "1");
    }
}
