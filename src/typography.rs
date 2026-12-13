//! Turn chapter HTML + a book stylesheet into wrapped, styled reading lines.

use crate::content::{chapter_markup_for_text, unescape};
use crate::css::{compute_style, ComputedStyle, CssSheet};
use tv6_ui::{ui_font, DisplayMetrics, RichAlign, RichLine, RichRun};

/// An unwrapped block of runs (one HTML paragraph, heading, or hard-broken line).
#[derive(Debug, Clone, PartialEq)]
pub struct FlowBlock {
    /// Alignment for every wrapped line (the last line of a justified
    /// paragraph is painted flush-left).
    pub align: RichAlign,
    /// First-line indent in pixels.
    pub indent: i32,
    /// Extra space before the first wrapped line, in pixels.
    pub margin_before: i32,
    /// Extra space after the last wrapped line, in pixels.
    pub margin_after: i32,
    /// Styled runs in order.
    pub runs: Vec<RichRun>,
}

impl FlowBlock {
    /// A single unstyled paragraph at the body size.
    pub fn plain(text: impl Into<String>, body_px: f32) -> Self {
        Self {
            align: RichAlign::Left,
            indent: 0,
            margin_before: 0,
            margin_after: (body_px * 0.35).round() as i32,
            runs: vec![RichRun::plain(text, body_px)],
        }
    }
}

/// Convert already-extracted plain paragraphs to default-styled blocks.
pub fn paragraphs_to_blocks(paragraphs: &[String], body_px: f32) -> Vec<FlowBlock> {
    paragraphs
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| FlowBlock::plain(p.clone(), body_px))
        .collect()
}

/// Walk chapter HTML and emit typographic blocks using `sheet`.
/// Comfortable default body size for book text on this panel.
///
/// Launcher chrome uses [`DisplayMetrics::text_px`] (`ppi / 40 × 5`, 35 px on
/// a 300 dpi Vision 6, about 3 mm). That matches button labels, not pages of
/// prose. Reading body is 16 typographic points at the panel PPI (about
/// 66.7 px / 5.6 mm on Vision 6).
pub fn reading_body_px(metrics: &DisplayMetrics) -> f32 {
    let from_pt = 16.0 * (metrics.pixels_per_inch as f32) / 72.0;
    from_pt.clamp(metrics.text_px() * 1.6, 120.0)
}

/// Pixel size for a chosen point size.
///
/// 16 pt uses the same value as [`reading_body_px`]. Smaller sizes can go
/// down to the chrome text size so a 12 pt step is actually smaller.
pub fn body_px_from_points(metrics: &DisplayMetrics, points: f32) -> f32 {
    if (points - 16.0).abs() < 0.01 {
        return reading_body_px(metrics);
    }
    let from_pt = points * (metrics.pixels_per_inch as f32) / 72.0;
    from_pt.clamp(metrics.text_px(), 120.0)
}

pub fn html_to_blocks(input: &str, sheet: &CssSheet, metrics: &DisplayMetrics) -> Vec<FlowBlock> {
    html_to_blocks_at(input, sheet, metrics, reading_body_px(metrics))
}

pub fn html_to_blocks_at(
    input: &str,
    sheet: &CssSheet,
    _metrics: &DisplayMetrics,
    body_px: f32,
) -> Vec<FlowBlock> {
    let prepared = chapter_markup_for_text(input);
    let trimmed = prepared.trim();
    if !trimmed.contains('<') {
        return trimmed
            .split(|c| c == '\n' || c == '\r')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| FlowBlock::plain(s, body_px))
            .collect();
    }
    let mut blocks = Vec::new();
    let mut current_runs: Vec<RichRun> = Vec::new();
    let mut current_style = ComputedStyle::body();
    let mut in_block = false;
    let mut in_tag = false;
    let mut tag = String::new();
    let mut text = String::new();
    let mut inline_stack: Vec<ComputedStyle> = Vec::new();

    let flush_text = |text: &mut String,
                      runs: &mut Vec<RichRun>,
                      style: &ComputedStyle,
                      in_block: bool| {
        if text.is_empty() || !in_block {
            text.clear();
            return;
        }
        let raw = unescape(text);
        text.clear();
        let collapsed = collapse_ws(&raw);
        if collapsed.is_empty() {
            return;
        }
        // Drop a leading space at the start of a block.
        let piece = if runs.is_empty() {
            collapsed.trim_start().to_string()
        } else {
            collapsed
        };
        if piece.is_empty() {
            return;
        }
        push_run(runs, style, piece, body_px);
    };

    let flush_block = |blocks: &mut Vec<FlowBlock>,
                       runs: &mut Vec<RichRun>,
                       style: &ComputedStyle| {
        if runs.is_empty() {
            return;
        }
        let indent = (style.indent_em * body_px).round() as i32;
        let margin_before = (style.margin_top_em * body_px).round() as i32;
        let margin_after = (style.margin_bottom_em * body_px).round() as i32;
        blocks.push(FlowBlock {
            align: style.align,
            indent: indent.max(0),
            margin_before: margin_before.max(0),
            margin_after: margin_after.max(0),
            runs: std::mem::take(runs),
        });
    };

    for c in prepared.chars() {
        if in_tag {
            if c == '>' {
                in_tag = false;
                let raw_tag = std::mem::take(&mut tag);
                let closing = raw_tag.trim_start().starts_with('/');
                let name = tag_name(&raw_tag);
                if name.is_empty() || name.starts_with('!') {
                    continue;
                }
                if is_skip_tag(&name) {
                    continue;
                }
                if is_block_tag(&name) {
                    flush_text(&mut text, &mut current_runs, &current_inline(&inline_stack, &current_style), in_block);
                    if closing || name == "br" || name == "hr" {
                        if name == "hr" && current_runs.is_empty() && in_block {
                            // thin spacer
                            current_runs.push(RichRun::plain(" ", body_px * 0.5));
                        }
                        flush_block(&mut blocks, &mut current_runs, &current_style);
                        if closing || name == "hr" {
                            in_block = false;
                            inline_stack.clear();
                            current_style = ComputedStyle::body();
                        }
                        // <br> stays in the same block style: open a continuation
                        // with indent 0 and no extra top margin.
                        if name == "br" {
                            current_style.indent_em = 0.0;
                            current_style.margin_top_em = 0.0;
                            in_block = true;
                        }
                    } else {
                        flush_block(&mut blocks, &mut current_runs, &current_style);
                        let classes = tag_classes(&raw_tag);
                        let inline = tag_style(&raw_tag);
                        current_style = compute_style(
                            sheet,
                            &name,
                            &classes,
                            inline.as_deref(),
                            None,
                            body_px,
                        );
                        inline_stack.clear();
                        in_block = true;
                    }
                } else if is_inline_tag(&name) {
                    flush_text(&mut text, &mut current_runs, &current_inline(&inline_stack, &current_style), in_block);
                    if !in_block {
                        current_style = compute_style(sheet, "p", &[], None, None, body_px);
                        in_block = true;
                    }
                    if closing {
                        if !inline_stack.is_empty() {
                            inline_stack.pop();
                        }
                    } else if !raw_tag.trim_end().ends_with('/') {
                        let classes = tag_classes(&raw_tag);
                        let inline = tag_style(&raw_tag);
                        let parent = current_inline(&inline_stack, &current_style);
                        let mut st = compute_style(
                            sheet,
                            &name,
                            &classes,
                            inline.as_deref(),
                            Some(&parent),
                            body_px,
                        );
                        apply_inline_tag(&mut st, &name, body_px);
                        inline_stack.push(st);
                    }
                }
            } else {
                tag.push(c);
            }
        } else if c == '<' {
            flush_text(&mut text, &mut current_runs, &current_inline(&inline_stack, &current_style), in_block);
            in_tag = true;
            tag.clear();
        } else {
            if !in_block {
                current_style = compute_style(sheet, "p", &[], None, None, body_px);
                in_block = true;
            }
            text.push(c);
        }
    }
    flush_text(&mut text, &mut current_runs, &current_inline(&inline_stack, &current_style), in_block);
    flush_block(&mut blocks, &mut current_runs, &current_style);
    blocks
}

fn current_inline(stack: &[ComputedStyle], block: &ComputedStyle) -> ComputedStyle {
    stack.last().cloned().unwrap_or_else(|| block.clone())
}

fn apply_inline_tag(style: &mut ComputedStyle, tag: &str, body_px: f32) {
    match tag {
        "strong" | "b" => style.bold = true,
        "em" | "i" => style.italic = true,
        "sup" | "sub" => {
            style.size_px = Some(style.resolved_px(body_px) * 0.7);
            style.size_em *= 0.7;
        }
        "small" => {
            style.size_px = Some(style.resolved_px(body_px) * 0.85);
            style.size_em *= 0.85;
        }
        _ => {}
    }
}

fn push_run(runs: &mut Vec<RichRun>, style: &ComputedStyle, text: String, body_px: f32) {
    let run = RichRun {
        text,
        size_px: style.resolved_px(body_px),
        bold: style.bold,
        italic: style.italic,
        kaiti: style.kaiti,
    };
    if let Some(last) = runs.last_mut() {
        if last.size_px == run.size_px
            && last.bold == run.bold
            && last.italic == run.italic
            && last.kaiti == run.kaiti
        {
            last.text.push_str(&run.text);
            return;
        }
    }
    runs.push(run);
}

fn collapse_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for c in input.chars() {
        if c.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = false;
            out.push(c);
        }
    }
    out
}

fn tag_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('/')
        .split(|ch: char| ch.is_whitespace() || ch == '/' || ch == '>')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn tag_classes(raw: &str) -> Vec<String> {
    attr_value(raw, "class")
        .map(|v| {
            v.split_whitespace()
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn tag_style(raw: &str) -> Option<String> {
    attr_value(raw, "style")
}

fn attr_value(raw: &str, name: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let pat = format!("{name}=");
    let idx = lower.find(&pat)?;
    let after = raw[idx + pat.len()..].trim_start();
    let mut chars = after.chars();
    match chars.next() {
        Some(q @ '"') | Some(q @ '\'') => {
            let rest: String = chars.collect();
            Some(rest.split(q).next().unwrap_or("").to_string())
        }
        Some(_) => Some(
            after
                .split(|c: char| c.is_whitespace() || c == '>')
                .next()
                .unwrap_or("")
                .to_string(),
        ),
        None => None,
    }
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "div"
            | "li"
            | "tr"
            | "blockquote"
            | "section"
            | "article"
            | "header"
            | "br"
            | "hr"
            | "ul"
            | "ol"
            | "table"
    )
}

fn is_inline_tag(name: &str) -> bool {
    matches!(
        name,
        "span"
            | "strong"
            | "b"
            | "em"
            | "i"
            | "u"
            | "a"
            | "font"
            | "sup"
            | "sub"
            | "small"
            | "q"
            | "cite"
            | "label"
    )
}

fn is_skip_tag(name: &str) -> bool {
    matches!(name, "img" | "svg" | "video" | "source" | "link" | "meta" | "col" | "input")
}

fn char_width(ch: char, px: f32, kaiti: bool) -> f32 {
    if let Some(font) = ui_font() {
        let adv = font.advance_styled(ch, px, kaiti);
        if adv > 0.0 {
            return adv;
        }
    }
    if ch.is_ascii() {
        px * 0.55
    } else {
        px
    }
}

/// Line box height for a run size.
///
/// Matches the chrome formula (`px * 1.25 + 8` when a TTF is loaded) but is
/// based on the run size itself, so a larger reading body gets matching
/// leading rather than the launcher label metrics.
pub fn line_advance_for_size(_metrics: &DisplayMetrics, size_px: f32) -> i32 {
    let size_px = size_px.max(1.0);
    if ui_font().is_some() {
        (size_px * 1.25 + 8.0).round().max(1.0) as i32
    } else {
        (size_px * 1.2 + 8.0).round().max(1.0) as i32
    }
}

/// Wrap flow blocks to the reading width, producing styled lines.
pub fn wrap_blocks(blocks: &[FlowBlock], max_width: f32, metrics: &DisplayMetrics) -> Vec<RichLine> {
    let mut out = Vec::new();
    for block in blocks {
        wrap_one(block, max_width, metrics, &mut out);
    }
    out
}

fn wrap_one(block: &FlowBlock, max_width: f32, metrics: &DisplayMetrics, out: &mut Vec<RichLine>) {
    let mut lines: Vec<(Vec<RichRun>, bool)> = Vec::new(); // runs, is_first
    let mut current: Vec<RichRun> = Vec::new();
    let mut width = 0.0f32;
    let mut first = true;

    let limit_for = |first: bool, empty: bool| -> f32 {
        let indent = if first && empty { block.indent as f32 } else { 0.0 };
        (max_width - indent).max(metrics.touch_target_minimum() as f32)
    };

    let flush = |current: &mut Vec<RichRun>, lines: &mut Vec<(Vec<RichRun>, bool)>, first: &mut bool| {
        if current.is_empty() {
            return;
        }
        lines.push((std::mem::take(current), *first));
        *first = false;
    };

    for run in &block.runs {
        for ch in run.text.chars() {
            let w = char_width(ch, run.size_px, run.kaiti);
            let limit = limit_for(first, current.is_empty());
            if !current.is_empty() && width + w > limit {
                flush(&mut current, &mut lines, &mut first);
                width = 0.0;
            }
            if let Some(last) = current.last_mut() {
                if last.size_px == run.size_px
                    && last.bold == run.bold
                    && last.italic == run.italic
                    && last.kaiti == run.kaiti
                {
                    last.text.push(ch);
                    width += w;
                    continue;
                }
            }
            current.push(RichRun {
                text: ch.to_string(),
                size_px: run.size_px,
                bold: run.bold,
                italic: run.italic,
                kaiti: run.kaiti,
            });
            width += w;
        }
    }
    flush(&mut current, &mut lines, &mut first);
    if lines.is_empty() {
        return;
    }
    let last_idx = lines.len() - 1;
    for (i, (runs, is_first)) in lines.into_iter().enumerate() {
        let max_px = runs.iter().map(|r| r.size_px).fold(0.0f32, f32::max);
        let mut height = line_advance_for_size(metrics, max_px.max(reading_body_px(metrics)));
        if is_first {
            height += block.margin_before;
        }
        if i == last_idx {
            height += block.margin_after;
        }
        let align = if block.align == RichAlign::Justify && i == last_idx {
            RichAlign::Left
        } else {
            block.align
        };
        out.push(RichLine {
            align,
            indent: if is_first { block.indent } else { 0 },
            height: height.max(1),
            runs,
        });
    }
}

/// Width used to wrap immersive reading pages.
pub fn reading_wrap_width(metrics: &DisplayMetrics) -> f32 {
    let content = metrics.content_rect(false, false);
    let pad = metrics.text_scale().max(2) * 2;
    (content.width - pad).max(metrics.touch_target_minimum()) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::{sanitize_book_css, CssSheet};
    use tv6_ui::VISION6_METRICS;

    fn sheet() -> CssSheet {
        CssSheet::parse(&sanitize_book_css(
            r#"
            .secondTitle { font-size: 1.3em; font-weight: normal; text-indent: 0; text-align: center; margin: 0.8em 0 1em 0; }
            .content { font-size: 1em; text-indent: 2em; text-align: justify; }
            .quotation { font-size: 1em; text-indent: 2em; font-family: "楷体"; text-align: justify; }
            .content-center { text-align: center; text-indent: 0; }
            .bold { font-weight: bold; }
            "#,
        ))
    }

    #[test]
    fn title_is_larger_than_body_and_quotation_is_kaiti() {
        let html = r#"
            <html><body>
            <h2 class="secondTitle">第1回 启程</h2>
            <p class="quotation">诗曰：</p>
            <p class="quotation">窗外的风穿过树梢，带来远处山谷的回声。</p>
            <p class="content">这是正文第一段，字号应当小于章标。</p>
            <p class="content">这里有<strong>加粗</strong>和<span class="bold">粗体类</span>。</p>
            <p class="content-center">居中一行</p>
            </body></html>
        "#;
        let blocks = html_to_blocks(html, &sheet(), &VISION6_METRICS);
        assert!(blocks.len() >= 5, "blocks={}", blocks.len());
        let title = &blocks[0];
        let body = blocks
            .iter()
            .find(|b| b.runs.iter().any(|r| r.text.contains("正文第一段")))
            .expect("body");
        let quote = blocks
            .iter()
            .find(|b| b.runs.iter().any(|r| r.text.contains("诗曰")))
            .expect("quote");
        let title_px = title.runs.iter().map(|r| r.size_px).fold(0.0, f32::max);
        let body_px = body.runs.iter().map(|r| r.size_px).fold(0.0, f32::max);
        assert!(
            title_px > body_px + 4.0,
            "title {title_px} should exceed body {body_px}"
        );
        assert_eq!(title.align, RichAlign::Center);
        assert_eq!(title.indent, 0);
        assert!(quote.runs.iter().any(|r| r.kaiti), "quotation should request kaiti");
        assert!(body.indent > 0, "content indent");
        let bold_block = blocks
            .iter()
            .find(|b| b.runs.iter().any(|r| r.text.contains("加粗")))
            .expect("bold");
        assert!(
            bold_block
                .runs
                .iter()
                .any(|r| r.text.contains("加粗") && r.bold),
            "strong must be bold: {:?}",
            bold_block.runs
        );
        assert!(
            bold_block
                .runs
                .iter()
                .any(|r| r.text.contains("粗体类") && r.bold),
            ".bold class must be bold"
        );
        let center = blocks
            .iter()
            .find(|b| b.runs.iter().any(|r| r.text.contains("居中一行")))
            .expect("center");
        assert_eq!(center.align, RichAlign::Center);
        assert_eq!(center.indent, 0);
    }

    #[test]
    fn style_tags_are_stripped_and_never_become_body() {
        let html = r#"<html><head><style>.wr-mock-css-token { font-size: 99px; }</style></head>
            <body><h2 class="secondTitle">第1回</h2><p class="content">正文一段。</p></body></html>"#;
        let blocks = html_to_blocks(html, &sheet(), &VISION6_METRICS);
        let text: String = blocks.iter().flat_map(|b| b.runs.iter().map(|r| r.text.as_str())).collect();
        assert!(!text.contains("wr-mock-css-token"), "stylesheet must not appear as text: {text}");
        assert!(!text.contains("99px"));
        assert!(text.contains("第1回"));
        assert!(text.contains("正文一段"));
    }

    #[test]
    fn wrapped_title_line_is_taller_than_body_line() {
        let html = r#"<body>
            <h2 class="secondTitle">第1回 启程</h2>
            <p class="content">这是正文第一段，字号应当小于章标。窗外的风穿过树梢，带来远处山谷的回声。</p>
            </body>"#;
        let blocks = html_to_blocks(html, &sheet(), &VISION6_METRICS);
        let lines = wrap_blocks(&blocks, reading_wrap_width(&VISION6_METRICS), &VISION6_METRICS);
        assert!(lines.len() >= 2);
        let title = &lines[0];
        let body = lines.iter().find(|l| l.text().contains("正文")).expect("body line");
        assert!(
            title.height > body.height,
            "title height {} vs body {}",
            title.height,
            body.height
        );
        assert_eq!(title.align, RichAlign::Center);
    }

    #[test]
    fn reading_body_is_comfortable_on_vision6() {
        let chrome = VISION6_METRICS.text_px();
        let body = reading_body_px(&VISION6_METRICS);
        // Chrome labels stay ~35px; body must be a real reading size.
        assert!((chrome - 35.0).abs() < 0.5, "chrome text_px={chrome}");
        assert!(
            (body - (16.0 * 300.0 / 72.0)).abs() < 0.5,
            "Vision 6 body should be 16pt at 300 dpi (~66.7px), got {body}"
        );
        assert!(body >= chrome * 1.8, "body {body} vs chrome {chrome}");
        let html = r#"<body><p class="content">这是正文第一段。</p></body>"#;
        let blocks = html_to_blocks(html, &sheet(), &VISION6_METRICS);
        let body_run = blocks
            .iter()
            .flat_map(|b| b.runs.iter())
            .find(|r| r.text.contains("正文"))
            .expect("body run");
        assert!((body_run.size_px - body).abs() < 0.5, "run {}", body_run.size_px);
        let adv = line_advance_for_size(&VISION6_METRICS, body) as f32;
        assert!(
            adv > body,
            "leading must exceed glyph size: advance={adv} body={body}"
        );
    }
}
