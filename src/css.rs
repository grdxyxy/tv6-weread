//! A small subset of CSS used by WeRead chapter stylesheets (e_2).
//!
//! This is not a full CSS engine. It understands simple tag and class
//! selectors and the typography properties we actually paint: font-size,
//! font-weight, font-style, font-family (kaiti only), text-align,
//! text-indent, and vertical margins.

use tv6_ui::RichAlign;

/// One simple selector: optional tag plus required classes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    /// Lowercase tag name, if the selector names one (`h2`, `span`).
    pub tag: Option<String>,
    /// All of these classes must be present.
    pub classes: Vec<String>,
}

/// A rule with one or more selectors sharing the same declarations.
#[derive(Debug, Clone, PartialEq)]
pub struct CssRule {
    /// Selectors in source order.
    pub selectors: Vec<Selector>,
    /// Lowercase property names to raw values (no `!important`).
    pub decls: Vec<(String, String)>,
}

/// Parsed chapter stylesheet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CssSheet {
    /// Rules in source order (later rules override earlier ones).
    pub rules: Vec<CssRule>,
}

impl CssSheet {
    /// Empty sheet (tag defaults only).
    pub fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    /// Parse a sanitized CSS string.
    pub fn parse(css: &str) -> Self {
        let mut rules = Vec::new();
        let stripped = strip_comments(css);
        let mut rest = stripped.as_str();
        while let Some((selector_src, body, next)) = next_rule(rest) {
            rest = next;
            let selector_src = selector_src.trim();
            if selector_src.is_empty() || selector_src.starts_with('@') {
                continue;
            }
            let selectors: Vec<Selector> = selector_src
                .split(',')
                .filter_map(parse_selector)
                .collect();
            if selectors.is_empty() {
                continue;
            }
            let decls = parse_decls(body);
            if decls.is_empty() {
                continue;
            }
            rules.push(CssRule { selectors, decls });
        }
        Self { rules }
    }

    /// Declarations from every rule that matches `tag` + `classes`.
    pub fn matching_decls(&self, tag: &str, classes: &[String]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for rule in &self.rules {
            if rule
                .selectors
                .iter()
                .any(|sel| selector_matches(sel, tag, classes))
            {
                out.extend(rule.decls.iter().cloned());
            }
        }
        out
    }
}

fn selector_matches(sel: &Selector, tag: &str, classes: &[String]) -> bool {
    if let Some(want) = &sel.tag {
        if want != tag {
            return false;
        }
    }
    sel.classes.iter().all(|c| classes.iter().any(|h| h == c))
}

fn parse_selector(raw: &str) -> Option<Selector> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('@') || s == "*" {
        return None;
    }
    // Only the right-most simple selector is used (`p.content span.xiaozi`
    // matches a `span.xiaozi`).
    let last = s
        .split(|c: char| c.is_whitespace() || c == '>' || c == '+' || c == '~')
        .filter(|p| !p.is_empty())
        .last()
        .unwrap_or(s)
        .trim();
    let last = last.split([':', '[']).next().unwrap_or(last).trim();
    if last.is_empty() || last.starts_with('#') {
        return None;
    }
    let mut tag = None;
    let mut classes = Vec::new();
    let mut rest = last;
    if !rest.starts_with('.') && !rest.starts_with('#') {
        let idx = rest.find('.').or_else(|| rest.find('#')).unwrap_or(rest.len());
        let name = &rest[..idx];
        if !name.is_empty() {
            if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return None;
            }
            tag = Some(name.to_ascii_lowercase());
        }
        rest = &rest[idx..];
    }
    for part in rest.split('.').filter(|s| !s.is_empty()) {
        let name = part.split(['#', ':']).next().unwrap_or(part);
        if name.is_empty() || name.starts_with('#') {
            continue;
        }
        classes.push(name.to_string());
    }
    if tag.is_none() && classes.is_empty() {
        return None;
    }
    Some(Selector { tag, classes })
}

fn parse_decls(body: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in body.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((name, value)) = part.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let mut value = value.trim();
        if let Some(idx) = value.find('!') {
            // drop !important
            value = value[..idx].trim();
        }
        if name.is_empty() || value.is_empty() {
            continue;
        }
        out.push((name, value.to_string()));
    }
    out
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        if let Some(end) = rest.find("*/") {
            rest = &rest[end + 2..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn next_rule(src: &str) -> Option<(&str, &str, &str)> {
    let start = src.find(|c: char| !c.is_whitespace())?;
    let src = &src[start..];
    let open = src.find('{')?;
    let selector = &src[..open];
    // Skip @-rules, including @media { ... } with nested braces.
    let mut depth = 0i32;
    let bytes = src.as_bytes();
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    let body = &src[open + 1..i];
                    let next = &src[i + 1..];
                    return Some((selector, body, next));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Drop hostile `font-size: 0` declarations (plugin `sanitize_book_css`).
pub fn sanitize_book_css(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let lower = css.to_ascii_lowercase();
    let mut i = 0;
    while i < css.len() {
        if css.is_char_boundary(i) && lower[i..].starts_with("font-size") {
            let after = i + "font-size".len();
            let rest = &lower[after..];
            let trimmed_start = rest.find(|c: char| !c.is_whitespace()).unwrap_or(0);
            if rest[trimmed_start..].starts_with(':') {
                let value_at = after + trimmed_start + 1;
                let value = lower[value_at..].trim_start();
                let skip_ws = lower[value_at..].len() - value.len();
                if is_zero_font_size(value) {
                    let abs = value_at + skip_ws;
                    let cut = css[abs..]
                        .find([';', '}'])
                        .map(|n| abs + n)
                        .unwrap_or(css.len());
                    if css.as_bytes().get(cut) == Some(&b';') {
                        i = cut + 1;
                    } else {
                        i = cut;
                    }
                    continue;
                }
            }
        }
        let ch = css[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_zero_font_size(value: &str) -> bool {
    let v = value.trim_start();
    let Some(rest) = v.strip_prefix('0') else {
        return false;
    };
    let rest = rest.trim_start();
    rest.is_empty()
        || rest.starts_with(';')
        || rest.starts_with('}')
        || rest.starts_with('!')
        || rest.starts_with(',')
        || starts_zero_unit(&format!("0{rest}"))
}

fn starts_zero_unit(value: &str) -> bool {
    let v = value.trim_start();
    let Some(rest) = v.strip_prefix('0') else {
        return false;
    };
    let rest = rest.trim_start();
    matches!(
        rest,
        x if x.starts_with("px")
            || x.starts_with("em")
            || x.starts_with("pt")
            || x.starts_with("rem")
            || x.starts_with("ex")
            || x.starts_with('%')
    )
}

/// Length in pixels, relative to `em_px` for `em` / `%` units.
pub fn parse_length(value: &str, em_px: f32) -> Option<f32> {
    let v = value.trim().to_ascii_lowercase();
    if v == "0" {
        return Some(0.0);
    }
    if let Some(num) = v.strip_suffix("px") {
        return num.trim().parse().ok();
    }
    if let Some(num) = v.strip_suffix("pt") {
        return num.trim().parse::<f32>().ok().map(|n| n * 96.0 / 72.0);
    }
    if let Some(num) = v.strip_suffix("rem").or_else(|| v.strip_suffix("em")) {
        return num.trim().parse::<f32>().ok().map(|n| n * em_px);
    }
    if let Some(num) = v.strip_suffix('%') {
        return num.trim().parse::<f32>().ok().map(|n| n / 100.0 * em_px);
    }
    v.parse().ok()
}

/// Apply typography declarations onto an existing computed style.
pub fn apply_decls(style: &mut ComputedStyle, decls: &[(String, String)], em_px: f32) {
    for (name, value) in decls {
        match name.as_str() {
            "font-size" => {
                if let Some(px) = parse_length(value, em_px) {
                    style.size_px = Some(px);
                    if em_px > 0.0 {
                        style.size_em = px / em_px;
                    }
                }
            }
            "font-weight" => {
                style.bold = is_bold_weight(value);
            }
            "font-style" => {
                let v = value.trim().to_ascii_lowercase();
                style.italic = v == "italic" || v == "oblique";
            }
            "font-family" => {
                if family_is_kaiti(value) {
                    style.kaiti = true;
                }
            }
            "text-align" => {
                if let Some(a) = parse_align(value) {
                    style.align = a;
                }
            }
            "text-indent" => {
                if let Some(px) = parse_length(value, em_px) {
                    style.indent_em = if em_px > 0.0 { px / em_px } else { 0.0 };
                }
            }
            "margin-top" => {
                if let Some(px) = parse_length(value, em_px) {
                    style.margin_top_em = if em_px > 0.0 { px / em_px } else { 0.0 };
                }
            }
            "margin-bottom" => {
                if let Some(px) = parse_length(value, em_px) {
                    style.margin_bottom_em = if em_px > 0.0 { px / em_px } else { 0.0 };
                }
            }
            "margin" => apply_margin_shorthand(style, value, em_px),
            _ => {}
        }
    }
}

fn apply_margin_shorthand(style: &mut ComputedStyle, value: &str, em_px: f32) {
    let parts: Vec<&str> = value.split_whitespace().collect();
    if parts.is_empty() {
        return;
    }
    let lens: Vec<Option<f32>> = parts.iter().map(|p| parse_length(p, em_px)).collect();
    let top = lens.first().copied().flatten();
    let bottom = match parts.len() {
        1 => top,
        2 | 3 => lens.get(2).copied().flatten().or(lens.get(0).copied().flatten()),
        _ => lens.get(2).copied().flatten(),
    };
    if let Some(px) = top {
        style.margin_top_em = if em_px > 0.0 { px / em_px } else { 0.0 };
    }
    if let Some(px) = bottom {
        style.margin_bottom_em = if em_px > 0.0 { px / em_px } else { 0.0 };
    }
}

fn is_bold_weight(value: &str) -> bool {
    let v = value.trim().to_ascii_lowercase();
    if v == "bold" || v == "bolder" {
        return true;
    }
    if v == "normal" || v == "lighter" {
        return false;
    }
    v.parse::<u16>().map(|n| n >= 600).unwrap_or(false)
}

fn family_is_kaiti(value: &str) -> bool {
    let v = value.to_ascii_lowercase();
    v.contains("楷")
        || v.contains("kaiti")
        || v.contains("kai-ti")
        || v.contains("kai ti")
        || v.contains("stkaiti")
        || v.contains("tsanger")
        || v.contains("fangsong")
        || v.contains("仿宋")
}

fn parse_align(value: &str) -> Option<RichAlign> {
    match value.trim().to_ascii_lowercase().as_str() {
        "left" | "start" => Some(RichAlign::Left),
        "right" | "end" => Some(RichAlign::Right),
        "center" => Some(RichAlign::Center),
        "justify" => Some(RichAlign::Justify),
        _ => None,
    }
}

/// Computed typography for a block or inline run.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputedStyle {
    /// Size relative to the reading body, before an absolute override.
    pub size_em: f32,
    /// Absolute pixel size, when CSS used `px` or after resolving `em`.
    pub size_px: Option<f32>,
    /// Heavier weight.
    pub bold: bool,
    /// Italic / oblique.
    pub italic: bool,
    /// Prefer a kaiti face.
    pub kaiti: bool,
    /// Paragraph alignment.
    pub align: RichAlign,
    /// First-line indent, in ems of the body size.
    pub indent_em: f32,
    /// Space before the block, in ems of the body size.
    pub margin_top_em: f32,
    /// Space after the block, in ems of the body size.
    pub margin_bottom_em: f32,
}

impl ComputedStyle {
    /// Default body paragraph (no indent until CSS says so).
    pub fn body() -> Self {
        Self {
            size_em: 1.0,
            size_px: None,
            bold: false,
            italic: false,
            kaiti: false,
            align: RichAlign::Left,
            indent_em: 0.0,
            margin_top_em: 0.0,
            margin_bottom_em: 0.35,
        }
    }

    /// Tag-level defaults used when no stylesheet is present.
    pub fn for_tag(tag: &str) -> Self {
        let mut s = Self::body();
        match tag {
            "h1" => {
                s.size_em = 1.5;
                s.bold = true;
                s.align = RichAlign::Center;
                s.indent_em = 0.0;
                s.margin_top_em = 0.5;
                s.margin_bottom_em = 0.7;
            }
            "h2" => {
                s.size_em = 1.3;
                s.bold = true;
                s.align = RichAlign::Center;
                s.indent_em = 0.0;
                s.margin_top_em = 0.5;
                s.margin_bottom_em = 0.6;
            }
            "h3" => {
                s.size_em = 1.2;
                s.bold = true;
                s.indent_em = 0.0;
                s.margin_top_em = 0.4;
                s.margin_bottom_em = 0.45;
            }
            "h4" | "h5" | "h6" => {
                s.size_em = 1.1;
                s.bold = true;
                s.indent_em = 0.0;
                s.margin_top_em = 0.35;
                s.margin_bottom_em = 0.4;
            }
            "blockquote" => {
                s.kaiti = true;
                s.indent_em = 0.0;
            }
            _ => {}
        }
        s
    }

    /// Pixel size of this style, given the body font size.
    pub fn resolved_px(&self, body_px: f32) -> f32 {
        self.size_px.unwrap_or(self.size_em * body_px).clamp(10.0, 120.0)
    }
}

/// Compute a style from a tag, its classes, an optional inline style, and the sheet.
pub fn compute_style(
    sheet: &CssSheet,
    tag: &str,
    classes: &[String],
    inline: Option<&str>,
    parent: Option<&ComputedStyle>,
    body_px: f32,
) -> ComputedStyle {
    let mut style = parent.cloned().unwrap_or_else(|| ComputedStyle::for_tag(tag));
    if parent.is_none() {
        style = ComputedStyle::for_tag(tag);
    }
    let em_px = parent.map(|p| p.resolved_px(body_px)).unwrap_or(body_px);
    let decls = sheet.matching_decls(tag, classes);
    apply_decls(&mut style, &decls, em_px);
    if let Some(inline) = inline {
        apply_decls(&mut style, &parse_decls(inline), em_px);
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOKISH: &str = r#"
        .secondTitle, .secondTitle1 {
            font-size: 1.3em;
            font-weight: normal;
            text-indent: 0;
            text-align: center;
            margin: 0.8em 0 1em 0;
        }
        .content { font-size: 1em; text-indent: 2em; text-align: justify; }
        .quotation { font-size: 1em; text-indent: 2em; font-family: "楷体", KaiTi; text-align: justify; }
        .quotation-right { font-family: KaiTi; text-align: right; text-indent: 0; }
        .content-center { text-align: center; text-indent: 0; }
        .bold { font-weight: bold; }
        span.xiaozi { font-size: 18px; font-weight: bold; }
        p { font-size: 0 !important; }
    "#;

    #[test]
    fn parse_title_and_quotation_rules() {
        let sheet = CssSheet::parse(&sanitize_book_css(BOOKISH));
        let title = compute_style(
            &sheet,
            "h2",
            &["secondTitle".into()],
            None,
            None,
            40.0,
        );
        assert!((title.resolved_px(40.0) - 52.0).abs() < 0.2, "size {}", title.resolved_px(40.0));
        assert!(!title.bold, "book CSS sets title weight to normal");
        assert_eq!(title.align, RichAlign::Center);
        assert_eq!(title.indent_em, 0.0);

        let quote = compute_style(&sheet, "p", &["quotation".into()], None, None, 40.0);
        assert!(quote.kaiti);
        assert!((quote.indent_em - 2.0).abs() < 0.01);
        assert_eq!(quote.align, RichAlign::Justify);

        let body = compute_style(&sheet, "p", &["content".into()], None, None, 40.0);
        assert!(!body.kaiti);
        assert!((body.indent_em - 2.0).abs() < 0.01);
        assert_eq!(body.align, RichAlign::Justify);
        assert!((body.resolved_px(40.0) - 40.0).abs() < 0.2);

        let center = compute_style(
            &sheet,
            "p",
            &["content-center".into()],
            None,
            None,
            40.0,
        );
        assert_eq!(center.align, RichAlign::Center);
        assert_eq!(center.indent_em, 0.0);
    }

    #[test]
    fn sanitize_drops_zero_font_size() {
        let raw = "p { font-size: 0; color: red; } .ok { font-size: 1.3em; }";
        let cleaned = sanitize_book_css(raw);
        assert!(!cleaned.to_ascii_lowercase().contains("font-size: 0"));
        let sheet = CssSheet::parse(&cleaned);
        let p = compute_style(&sheet, "p", &[], None, None, 40.0);
        assert!((p.resolved_px(40.0) - 40.0).abs() < 0.2, "zero size must not shrink body");
        let title = compute_style(&sheet, "p", &["ok".into()], None, None, 40.0);
        // class .ok is on p — wait, we computed p with class ok
        let titled = compute_style(&sheet, "p", &["ok".into()], None, None, 40.0);
        assert!((titled.resolved_px(40.0) - 52.0).abs() < 0.2);
        let _ = title;
    }
}
