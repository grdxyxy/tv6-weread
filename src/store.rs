//! Local data directory, settings, and chapter cache.
//!
//! Cookies and API keys are written only under the data directory, with mode
//! 0o600. They must never be committed.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const SETTINGS_NAME: &str = "settings.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Account {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub user_vid: String,
    #[serde(default)]
    pub login_method: String,
    #[serde(default)]
    pub login_time: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SettingsFile {
    #[serde(default)]
    pub device_fingerprint: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub cookies: BTreeMap<String, String>,
    #[serde(default)]
    pub wr_ticket: String,
    #[serde(default)]
    pub wr_wrpa: String,
    #[serde(default)]
    pub account: Account,
    #[serde(default)]
    pub mock_endpoint: Option<String>,
    /// Absolute path of the reading face. Empty means the built-in faces.
    #[serde(default)]
    pub reading_font_path: String,
    /// Body size in points. `0` means the 16 pt default.
    #[serde(default)]
    pub reading_body_pt: f32,
}

#[derive(Debug, Clone)]
pub struct Store {
    pub data_dir: PathBuf,
    pub settings: SettingsFile,
}

impl Store {
    pub fn open(data_dir: impl Into<PathBuf>) -> io::Result<Self> {
        let data_dir = data_dir.into();
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(data_dir.join("cache"))?;
        let path = data_dir.join(SETTINGS_NAME);
        let settings = if path.exists() {
            let text = fs::read_to_string(&path)?;
            serde_json::from_str(&text).unwrap_or_default()
        } else {
            SettingsFile::default()
        };
        let mut store = Self { data_dir, settings };
        store.ensure_fingerprint()?;
        Ok(store)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache")
    }

    pub fn book_cache_dir(&self, book_id: &str) -> PathBuf {
        self.cache_dir().join(safe_name(book_id))
    }

    pub fn is_logged_in(&self) -> bool {
        let key_ok = !self.settings.api_key.is_empty();
        let cookie_ok = self
            .settings
            .cookies
            .get("wr_skey")
            .map(|s| s.len() >= 8)
            .unwrap_or(false)
            || self
                .settings
                .cookies
                .get("wr_gid")
                .map(|s| s.len() >= 5)
                .unwrap_or(false);
        key_ok && cookie_ok
    }

    pub fn cookie_header(&self) -> String {
        cookie_header_from(&self.settings.cookies)
    }

    pub fn ensure_fingerprint(&mut self) -> io::Result<String> {
        if is_valid_fingerprint(&self.settings.device_fingerprint) {
            return Ok(self.settings.device_fingerprint.clone());
        }
        let mut bytes = [0u8; 4];
        getrandom::getrandom(&mut bytes).map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        let value = u32::from_be_bytes(bytes);
        self.settings.device_fingerprint = value.to_string();
        self.save()?;
        Ok(self.settings.device_fingerprint.clone())
    }

    pub fn save(&self) -> io::Result<()> {
        let path = self.data_dir.join(SETTINGS_NAME);
        let tmp = self.data_dir.join(format!("{SETTINGS_NAME}.tmp"));
        let json = serde_json::to_string_pretty(&self.settings)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, &path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    pub fn merge_set_cookie(&mut self, set_cookie: &str) {
        merge_set_cookie_into(&mut self.settings.cookies, set_cookie);
    }

    pub fn save_chapter(&self, book_id: &str, chapter_uid: &str, body: &str) -> io::Result<()> {
        let dir = self.book_cache_dir(book_id);
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("chapter_{}.xhtml", safe_name(chapter_uid)));
        fs::write(path, body.as_bytes())
    }

    pub fn load_chapter(&self, book_id: &str, chapter_uid: &str) -> io::Result<Option<String>> {
        let path = self
            .book_cache_dir(book_id)
            .join(format!("chapter_{}.xhtml", safe_name(chapter_uid)));
        if path.exists() {
            Ok(Some(fs::read_to_string(path)?))
        } else {
            Ok(None)
        }
    }

    pub fn save_book_css(&self, book_id: &str, css: &str) -> io::Result<()> {
        let dir = self.book_cache_dir(book_id);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("style.css"), css.as_bytes())
    }

    pub fn load_book_css(&self, book_id: &str) -> io::Result<Option<String>> {
        let path = self.book_cache_dir(book_id).join("style.css");
        if path.exists() {
            Ok(Some(fs::read_to_string(path)?))
        } else {
            Ok(None)
        }
    }

    pub fn save_catalog(&self, book_id: &str, json: &serde_json::Value) -> io::Result<()> {
        let dir = self.book_cache_dir(book_id);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("catalog.json"), serde_json::to_vec_pretty(json)?)
    }

    pub fn save_local_progress(&self, book_id: &str, progress: &LocalProgress) -> io::Result<()> {
        let dir = self.book_cache_dir(book_id);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("progress.json"), serde_json::to_vec_pretty(progress)?)
    }

    pub fn load_local_progress(&self, book_id: &str) -> io::Result<Option<LocalProgress>> {
        let path = self.book_cache_dir(book_id).join("progress.json");
        if path.exists() {
            let text = fs::read_to_string(path)?;
            Ok(serde_json::from_str(&text).ok())
        } else {
            Ok(None)
        }
    }

    pub fn clear_account(&mut self) -> io::Result<()> {
        let fp = self.settings.device_fingerprint.clone();
        let mock = self.settings.mock_endpoint.clone();
        self.settings = SettingsFile {
            device_fingerprint: fp,
            mock_endpoint: mock,
            ..SettingsFile::default()
        };
        self.save()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LocalProgress {
    pub chapter_uid: String,
    pub chapter_idx: i64,
    pub chapter_offset: i64,
    pub progress: i64,
    pub summary: String,
    pub page: usize,
}

fn is_valid_fingerprint(value: &str) -> bool {
    if value.is_empty() || value.len() > 10 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    value.parse::<u64>().map(|n| n <= u32::MAX as u64).unwrap_or(false)
}

fn safe_name(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// Default data directory: UDISK on device, otherwise a host-local path.
pub fn default_data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("TV6_WEREAD_HOME") {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let onboard = Path::new("/mnt/onboard");
    if onboard.is_dir() {
        return onboard.join("weread");
    }
    std::env::temp_dir().join("tv6-weread-data")
}


/// Format a Cookie header from a jar, sorted for stability.
pub fn cookie_header_from(cookies: &BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    parts.sort();
    parts.join("; ")
}

/// Merge a Set-Cookie value into a jar. Only wr_* plus the plugin allow-list.
pub fn merge_set_cookie_into(cookies: &mut BTreeMap<String, String>, set_cookie: &str) {
    // Only wr_* plus the small allow-list used by the plugin.
    for part in set_cookie.split(',') {
        // A Set-Cookie can contain expires=... which also has '='.
        let first = part.split(';').next().unwrap_or("").trim();
        if let Some((name, value)) = first.split_once('=') {
            let name = name.trim();
            let value = value.trim();
            let allowed = name.starts_with("wr_")
                || matches!(name, "ptcz" | "RK" | "pgv_pvid");
            if !allowed {
                continue;
            }
            if value.is_empty() {
                cookies.remove(name);
            } else {
                cookies.insert(name.to_string(), value.to_string());
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> Store {
        let dir = std::env::temp_dir().join(format!(
            "tv6-weread-store-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        Store::open(&dir).unwrap()
    }

    #[test]
    fn default_dir_prefers_env() {
        std::env::set_var("TV6_WEREAD_HOME", "/tmp/tv6-weread-home-test");
        assert_eq!(default_data_dir(), PathBuf::from("/tmp/tv6-weread-home-test"));
        std::env::remove_var("TV6_WEREAD_HOME");
    }

    #[test]
    fn fingerprint_and_mode_600() {
        let mut store = temp_store();
        let fp = store.ensure_fingerprint().unwrap();
        assert!(!fp.is_empty());
        assert!(fp.bytes().all(|b| b.is_ascii_digit()));
        let path = store.data_dir.join(SETTINGS_NAME);
        assert!(path.exists());
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn merge_set_cookie_keeps_weread_names_only() {
        let mut store = temp_store();
        store.merge_set_cookie("wr_skey=secretvalue; Path=/, sessionid=abc; Path=/");
        assert_eq!(
            store.settings.cookies.get("wr_skey").map(String::as_str),
            Some("secretvalue")
        );
        assert!(!store.settings.cookies.contains_key("sessionid"));
    }
}
