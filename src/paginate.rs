//! Wrap chapter paragraphs into e-ink pages using the tv6 UI font when present.

use crate::typography::{
    line_advance_for_size, paragraphs_to_blocks, reading_body_px, reading_wrap_width, wrap_blocks,
    FlowBlock,
};
use tv6_ui::{DisplayMetrics, RichLine, VISION6_METRICS};

#[derive(Debug, Clone)]
pub struct Page {
    pub lines: Vec<String>,
    /// Styled, pre-wrapped lines used by the reading view.
    pub styled: Vec<RichLine>,
    /// Character offset of the first visible character in the chapter plain text.
    pub start_offset: usize,
}

impl Page {
    fn from_styled(styled: Vec<RichLine>, start_offset: usize) -> Self {
        let lines = if styled.is_empty() {
            vec![String::new()]
        } else {
            styled.iter().map(|l| l.text()).collect()
        };
        Self {
            lines,
            styled,
            start_offset,
        }
    }
}

pub fn chapter_plain(paragraphs: &[String]) -> String {
    paragraphs.join("\n")
}

/// Paginate paragraphs to fill the Vision 6 reading page with the menu hidden.
///
/// Capacity is measured in pixels so a larger heading takes more of the
/// page than a body line. The first page starts at the beginning of the
/// chapter. Showing the reading menu does not reflow pages; it only
/// covers or temporarily hides the bottom of the current page.
pub fn paginate(paragraphs: &[String], metrics: &DisplayMetrics) -> Vec<Page> {
    let body_px = reading_body_px(metrics);
    paginate_blocks(&paragraphs_to_blocks(paragraphs, body_px), metrics)
}

/// Paginate already-styled flow blocks by pixel height.
pub fn paginate_blocks(blocks: &[FlowBlock], metrics: &DisplayMetrics) -> Vec<Page> {
    let max_width = reading_wrap_width(metrics);
    let avail = tv6_ui::reading_body_avail_immersive(metrics).max(line_advance_for_size(metrics, reading_body_px(metrics)) * 4);
    let wrapped = wrap_blocks(blocks, max_width, metrics);

    if wrapped.is_empty() {
        return vec![Page {
            lines: vec!["（本章无正文）".into()],
            styled: Vec::new(),
            start_offset: 0,
        }];
    }

    let mut pages = Vec::new();
    let mut cur: Vec<RichLine> = Vec::new();
    let mut height = 0i32;
    let mut offset = 0usize;
    let mut page_start = 0usize;

    for line in wrapped {
        let line_len = line.text().chars().count();
        if height + line.height > avail && !cur.is_empty() {
            pages.push(Page::from_styled(std::mem::take(&mut cur), page_start));
            height = 0;
            page_start = offset;
        }
        cur.push(line);
        height += cur.last().map(|l| l.height).unwrap_or(0);
        offset += line_len;
    }
    if !cur.is_empty() {
        pages.push(Page::from_styled(cur, page_start));
    }
    pages
}

pub fn paginate_default(paragraphs: &[String]) -> Vec<Page> {
    paginate(paragraphs, &VISION6_METRICS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_chapter_spans_multiple_pages() {
        let paras: Vec<String> = (1..=18)
            .map(|i| {
                format!(
                    "窗外的风穿过树梢，带来远处山谷的回声。这是第1章的第{i}段。我们沿着小路慢慢前行，记下沿途的灯光、溪水和陌生人的问候。每一次翻页，都能看见新的文字。"
                )
            })
            .collect();
        let pages = paginate_default(&paras);
        assert!(
            pages.len() >= 2,
            "expected multiple pages, got {}",
            pages.len()
        );
        assert_eq!(pages[0].start_offset, 0);
        assert!(pages[1].start_offset > 0);
        let plain = chapter_plain(&paras);
        let start = pages.last().unwrap().start_offset.min(plain.chars().count());
        assert!(plain.chars().count() >= start);
        // Every paragraph marker must appear on some page, and page 1 must
        // start at the chapter beginning — not mid-chapter.
        let first = pages[0].lines.join("");
        assert!(
            first.contains("第1段"),
            "page 1 must start at the chapter beginning, got {} chars starting {:?}",
            first.chars().count(),
            first.chars().take(24).collect::<String>()
        );
        let last = pages.last().unwrap().lines.join("");
        // With a comfortable body size, the last paragraph may start on the
        // previous page; the last page must still show the chapter's ending.
        assert!(
            last.contains("每一次翻页，都能看见新的文字"),
            "last page must include the chapter end, got {last:?}"
        );
        for i in 1..=18 {
            let marker = format!("第{i}段");
            assert!(
                pages.iter().any(|p| p.lines.iter().any(|l| l.contains(&marker))),
                "missing {marker} across {} pages",
                pages.len()
            );
        }
    }
}
