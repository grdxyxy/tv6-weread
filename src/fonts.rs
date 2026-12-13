//! Font files the reading menu can offer.
//!
//! User directories list every `.ttf` / `.otf` / `.ttc`. The Plato and
//! launcher font directories only contribute faces that look like body text,
//! so the large Noto script set is not shown as one row per file.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// One row in the font picker. An empty `path` means the built-in faces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontChoice {
    pub label: String,
    pub path: String,
}

pub const DEFAULT_BODY_PT: f32 = 16.0;
pub const MIN_BODY_PT: f32 = 12.0;
pub const MAX_BODY_PT: f32 = 28.0;

/// How many font rows fit under the title before the back button.
pub const FONT_PAGE_SIZE: usize = 8;

pub fn clamp_body_pt(points: f32) -> f32 {
    if points < MIN_BODY_PT || points > MAX_BODY_PT {
        DEFAULT_BODY_PT
    } else {
        points.round()
    }
}

pub fn step_body_pt(points: f32, delta: f32) -> f32 {
    (points + delta).clamp(MIN_BODY_PT, MAX_BODY_PT).round()
}

/// `默认` plus every eligible font file, in directory order.
pub fn reading_font_choices() -> Vec<FontChoice> {
    choices_in(&font_search_dirs())
}

pub(crate) fn choices_in(dirs: &[PathBuf]) -> Vec<FontChoice> {
    let mut out = vec![FontChoice {
        label: "默认".into(),
        path: String::new(),
    }];
    let mut seen = BTreeSet::new();
    for dir in dirs {
        collect_fonts(dir, &mut out, &mut seen);
    }
    out
}

fn font_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(extra) = std::env::var_os("TV6_WEREAD_FONTS") {
        dirs.push(PathBuf::from(extra));
    }
    dirs.push(PathBuf::from("/mnt/onboard/fonts"));
    dirs.push(PathBuf::from("/opt/plato-runtime/fonts"));
    dirs.push(PathBuf::from("/opt/tv6-launcher/fonts"));
    dirs
}

fn is_user_font_dir(dir: &Path) -> bool {
    if dir.ends_with("onboard/fonts") || dir.ends_with("mnt/onboard/fonts") {
        return true;
    }
    std::env::var_os("TV6_WEREAD_FONTS").is_some_and(|extra| Path::new(&extra) == dir)
}

fn looks_like_text_face(stem: &str) -> bool {
    let name = stem.to_ascii_lowercase();
    const KEYS: &[&str] = &[
        "droid",
        "kai",
        "kaiti",
        "song",
        "hei",
        "sourcehan",
        "cjk",
        "notosans-regular",
        "notoserif-regular",
        "notosanscjk",
        "notoserifcjk",
    ];
    KEYS.iter().any(|key| name.contains(key))
}

fn collect_fonts(dir: &Path, out: &mut Vec<FontChoice>, seen: &mut BTreeSet<String>) {
    let user_dir = is_user_font_dir(dir);
    let mut stack = vec![dir.to_path_buf()];
    let mut files = Vec::new();
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|ent| ent.file_name());
        for ent in entries {
            let path = ent.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext != "ttf" && ext != "otf" && ext != "ttc" {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("字体")
                .to_string();
            if !user_dir && !looks_like_text_face(&stem) {
                continue;
            }
            files.push((stem, path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (stem, path) in files {
        let key = path.to_string_lossy().to_string();
        if !seen.insert(key.clone()) {
            continue;
        }
        out.push(FontChoice {
            label: stem,
            path: key,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_pt_stays_at_sixteen_until_stepped() {
        assert_eq!(clamp_body_pt(0.0), 16.0);
        assert_eq!(clamp_body_pt(16.0), 16.0);
        assert_eq!(step_body_pt(16.0, 1.0), 17.0);
        assert_eq!(step_body_pt(16.0, -1.0), 15.0);
        assert_eq!(step_body_pt(12.0, -1.0), 12.0);
        assert_eq!(step_body_pt(28.0, 1.0), 28.0);
    }

    #[test]
    fn user_dir_lists_every_font_and_system_dir_filters() {
        let root = std::env::temp_dir().join(format!("tv6-weread-fonts-{}", std::process::id()));
        let user = root.join("mnt/onboard/fonts");
        let system = root.join("opt/plato-runtime/fonts");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(user.join("nested")).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(user.join("MyHand.ttf"), b"not-a-font").unwrap();
        std::fs::write(user.join("nested").join("Song.otf"), b"not-a-font").unwrap();
        std::fs::write(user.join("notes.txt"), b"skip").unwrap();
        std::fs::write(system.join("NotoSans-Regular.ttf"), b"x").unwrap();
        std::fs::write(system.join("NotoSansArabic-Regular.ttf"), b"x").unwrap();
        let choices = choices_in(&[user, system]);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(choices[0].label, "默认");
        assert!(choices[0].path.is_empty());
        let labels: Vec<_> = choices.iter().map(|c| c.label.as_str()).collect();
        assert!(labels.contains(&"MyHand"), "{labels:?}");
        assert!(labels.contains(&"Song"), "{labels:?}");
        assert!(labels.contains(&"NotoSans-Regular"), "{labels:?}");
        assert!(
            !labels.iter().any(|l| l.contains("Arabic") || l.contains("notes")),
            "{labels:?}"
        );
    }
}
