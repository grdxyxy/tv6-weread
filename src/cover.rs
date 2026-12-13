//! Bookshelf cover cache and decoding, after weread.koplugin `cover_cache.lua`
//! / `cover_thumbnail.lua` / `library.lua` (v1.7.1).

use crate::protocol::md5_hex;
use image::{imageops, DynamicImage, ImageEncoder};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tv6_ui::TileImage;

/// Plugin thumbnail bound (cover_cache.lua).
pub const THUMBNAIL_WIDTH: u32 = 300;
/// Plugin thumbnail bound (cover_cache.lua).
pub const THUMBNAIL_HEIGHT: u32 = 450;
/// Plugin maximum source image size.
pub const MAX_IMAGE_BYTES: usize = 3 * 1024 * 1024;
/// Plugin minimum cached file size.
pub const MIN_IMAGE_BYTES: usize = 16;
/// Plugin on-disk cache cap.
pub const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024;

const SOURCE_EXTS: [&str; 4] = ["jpg", "png", "webp", "gif"];

/// `{data_dir}/cache/covers`, under the UDISK data directory.
pub fn cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("cache").join("covers")
}

/// MD5 of the cover URL, same key as the plugin.
pub fn cache_key(url: &str) -> String {
    md5_hex(url.as_bytes())
}

/// Accept HTTPS covers; upgrade `http://wx.qlogo.cn/` to HTTPS (plugin `shelf_cover_url`).
/// Then raise WeRead CDN tokens to `t9` (plugin `normalize_cover_url`).
pub fn shelf_cover_url(raw: &str) -> Option<String> {
    let url = raw.trim();
    if url.is_empty() {
        return None;
    }
    if let Some(rest) = url.strip_prefix("https://") {
        if rest.is_empty() {
            return None;
        }
        return Some(normalize_cover_url(url));
    }
    if let Some(rest) = url.strip_prefix("http://wx.qlogo.cn/") {
        return Some(normalize_cover_url(&format!("https://wx.qlogo.cn/{rest}")));
    }
    None
}

/// Upgrade WeRead CDN cover URLs: `/t{digits}_` and `/s_` become `/t9_`.
pub fn normalize_cover_url(url: &str) -> String {
    let bytes = url.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 2);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b't' {
                let mut j = i + 2;
                let digits = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > digits && j < bytes.len() && bytes[j] == b'_' {
                    out.extend_from_slice(b"/t9_");
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < bytes.len() && bytes[i + 1] == b's' && bytes[i + 2] == b'_' {
                out.extend_from_slice(b"/t9_");
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| url.to_string())
}

/// Detect jpg/png/webp/gif from magic bytes (plugin `image_extension`).
pub fn image_extension(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
        return Some("jpg");
    }
    if data.len() >= 8 && data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some("webp");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("gif");
    }
    None
}

/// On-disk thumbnail cache under `{data_dir}/cache/covers`.
pub struct CoverCache {
    dir: PathBuf,
}

impl CoverCache {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            dir: cache_dir(data_dir.as_ref()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn thumb_path(&self, url: &str) -> PathBuf {
        self.dir.join(format!("{}.thumb.png", cache_key(url)))
    }

    fn valid_file(path: &Path) -> bool {
        fs::metadata(path)
            .map(|m| m.is_file() && m.len() >= MIN_IMAGE_BYTES as u64)
            .unwrap_or(false)
    }

    /// Cached thumbnail path if present.
    pub fn path_for(&self, url: &str) -> Option<PathBuf> {
        let path = self.thumb_path(url);
        if Self::valid_file(&path) {
            Some(path)
        } else {
            None
        }
    }

    fn source_path_for(&self, url: &str) -> Option<PathBuf> {
        let key = cache_key(url);
        for ext in SOURCE_EXTS {
            let path = self.dir.join(format!("{key}.{ext}"));
            if Self::valid_file(&path) {
                return Some(path);
            }
        }
        None
    }

    fn ensure_dir(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
        Ok(())
    }

    /// Load a thumbnail into an in-memory grayscale tile image.
    pub fn load(&self, url: &str) -> Option<TileImage> {
        let path = self.path_for(url)?;
        let data = fs::read(&path).ok()?;
        decode_tile_image(&data).ok()
    }

    /// Try to recover a thumbnail from a legacy full-resolution cache file.
    pub fn thumbnail_from_cached(&self, url: &str) -> Option<TileImage> {
        if let Some(image) = self.load(url) {
            return Some(image);
        }
        let source = self.source_path_for(url)?;
        let data = fs::read(&source).ok()?;
        let image = self.store(url, &data).ok()?;
        let _ = fs::remove_file(source);
        Some(image)
    }

    /// Decode `data`, write `{key}.thumb.png` atomically, and return the tile image.
    pub fn store(&self, url: &str, data: &[u8]) -> Result<TileImage, CoverError> {
        if data.len() < MIN_IMAGE_BYTES {
            return Err(CoverError::Empty);
        }
        if data.len() > MAX_IMAGE_BYTES {
            return Err(CoverError::TooLarge);
        }
        if image_extension(data).is_none() {
            return Err(CoverError::Unsupported);
        }
        let (width, height, pixels) = render_thumbnail(data)?;
        let image = TileImage::new(width, height, pixels).ok_or(CoverError::Decode)?;
        self.ensure_dir().map_err(CoverError::Io)?;
        let final_path = self.thumb_path(url);
        let part = self.dir.join(format!("{}.thumb.part.png", cache_key(url)));
        let _ = fs::remove_file(&part);
        let png = encode_png(image.width, image.height, image.pixels.as_ref())?;
        {
            let mut file = File::create(&part).map_err(CoverError::Io)?;
            file.write_all(&png).map_err(CoverError::Io)?;
            file.sync_all().map_err(CoverError::Io)?;
        }
        let _ = fs::set_permissions(&part, fs::Permissions::from_mode(0o600));
        fs::rename(&part, &final_path).map_err(|err| {
            let _ = fs::remove_file(&part);
            CoverError::Io(err)
        })?;
        let _ = fs::set_permissions(&final_path, fs::Permissions::from_mode(0o600));
        Ok(image)
    }

    /// Drop oldest cache files until the directory is under `max_bytes`.
    pub fn prune(&self, max_bytes: u64) -> usize {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut files = Vec::new();
        let mut total = 0u64;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "." || name == ".." || name.contains(".part.") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            total = total.saturating_add(size);
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((entry.path(), size, modified));
        }
        if total <= max_bytes {
            return 0;
        }
        files.sort_by_key(|(_, _, m)| *m);
        let mut removed = 0;
        for (path, size, _) in files {
            if total <= max_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
                removed += 1;
            }
        }
        removed
    }
}

/// Cover cache / decode failure. Messages never include the URL.
#[derive(Debug)]
pub enum CoverError {
    Empty,
    TooLarge,
    Unsupported,
    Decode,
    Io(io::Error),
}

impl std::fmt::Display for CoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoverError::Empty => write!(f, "cover response is empty or truncated"),
            CoverError::TooLarge => write!(f, "cover response is too large"),
            CoverError::Unsupported => write!(f, "unsupported cover image"),
            CoverError::Decode => write!(f, "cover decode failed"),
            CoverError::Io(_) => write!(f, "cover cache write failed"),
        }
    }
}

impl std::error::Error for CoverError {}

/// Decode raw image bytes to a grayscale thumbnail already fitted to 300×450.
pub fn render_thumbnail(data: &[u8]) -> Result<(u32, u32, Vec<u8>), CoverError> {
    let img = image::load_from_memory(data).map_err(|_| CoverError::Decode)?;
    let luma = to_luma(img);
    let (width, height) = luma.dimensions();
    if width == 0 || height == 0 {
        return Err(CoverError::Decode);
    }
    let ratio = (THUMBNAIL_WIDTH as f32 / width as f32)
        .min(THUMBNAIL_HEIGHT as f32 / height as f32)
        .min(1.0);
    let target_w = ((width as f32 * ratio).round() as u32).max(1);
    let target_h = ((height as f32 * ratio).round() as u32).max(1);
    let out = if target_w == width && target_h == height {
        luma
    } else {
        imageops::resize(&luma, target_w, target_h, imageops::FilterType::Triangle)
    };
    Ok((out.width(), out.height(), out.into_raw()))
}

fn to_luma(img: DynamicImage) -> image::GrayImage {
    img.to_luma8()
}

fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, CoverError> {
    let expected = width as usize * height as usize;
    if pixels.len() != expected {
        return Err(CoverError::Decode);
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(pixels, width, height, image::ExtendedColorType::L8)
        .map_err(|_| CoverError::Decode)?;
    Ok(out)
}

fn decode_tile_image(data: &[u8]) -> Result<TileImage, CoverError> {
    let img = image::load_from_memory(data).map_err(|_| CoverError::Decode)?;
    let luma = to_luma(img);
    TileImage::new(luma.width(), luma.height(), luma.into_raw()).ok_or(CoverError::Decode)
}

/// Build a distinctive synthetic cover for mock/preview (not a real book jacket).
pub fn synthesize_cover_png(seed: u8) -> Vec<u8> {
    let width = 240u32;
    let height = 360u32;
    let mut pixels = vec![0u8; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            let i = (y * width + x) as usize;
            let border = x < 12 || x >= width - 12 || y < 12 || y >= height - 12;
            if border {
                pixels[i] = 0x10;
                continue;
            }
            let band = ((y / 40) + u32::from(seed)) % 5;
            let base: u8 = match band {
                0 => 0x28,
                1 => 0x48,
                2 => 0x70,
                3 => 0xA0,
                _ => 0xC8,
            };
            let stripe = if (x + y + u32::from(seed) * 13) % 17 < 3 {
                0x20
            } else {
                0
            };
            let circ = {
                let cx = 120i32 + i32::from(seed) * 3;
                let cy = 140i32;
                let dx = x as i32 - cx;
                let dy = y as i32 - cy;
                dx * dx + dy * dy < (50 + i32::from(seed) * 4).pow(2)
            };
            pixels[i] = if circ { 0xE8u8.saturating_sub(seed) } else { base.saturating_add(stripe) };
        }
    }
    encode_png(width, height, &pixels).unwrap_or_else(|_| b"\x89PNG\r\n\x1a\n".to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tv6-cover-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn shelf_cover_url_accepts_https_and_upgrades_qlogo() {
        assert_eq!(
            shelf_cover_url("https://cdn.example/t7_abc.jpg").as_deref(),
            Some("https://cdn.example/t9_abc.jpg")
        );
        assert_eq!(
            shelf_cover_url("http://wx.qlogo.cn/mmhead/s_x").as_deref(),
            Some("https://wx.qlogo.cn/mmhead/t9_x")
        );
        assert!(shelf_cover_url("http://example.com/x.jpg").is_none());
        assert!(shelf_cover_url("").is_none());
        assert!(shelf_cover_url("  ").is_none());
    }

    #[test]
    fn normalize_cover_url_upgrades_tokens() {
        assert_eq!(
            normalize_cover_url("https://host/t1_foo/s_bar"),
            "https://host/t9_foo/t9_bar"
        );
        assert_eq!(
            normalize_cover_url("https://host/path/t12_cover.jpg"),
            "https://host/path/t9_cover.jpg"
        );
    }

    #[test]
    fn cache_roundtrip_and_hit() {
        let dir = temp_dir();
        let cache = CoverCache::new(&dir);
        let url = "https://weread.qq.com/mock/cover/test.png";
        assert!(cache.path_for(url).is_none());
        let png = synthesize_cover_png(3);
        assert_eq!(image_extension(&png), Some("png"));
        let first = cache.store(url, &png).expect("store");
        assert!(first.width > 0 && first.height > 0);
        assert!(cache.path_for(url).is_some());
        let hit = cache.load(url).expect("hit");
        assert_eq!(hit.width, first.width);
        assert_eq!(hit.height, first.height);
        assert_eq!(hit.pixels.as_ref(), first.pixels.as_ref());
        // Second store overwrites; still a hit.
        let _ = cache.store(url, &png).unwrap();
        assert!(cache.path_for(url).is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn store_rejects_empty_and_unsupported() {
        let dir = temp_dir();
        let cache = CoverCache::new(&dir);
        let url = "https://weread.qq.com/mock/cover/bad.png";
        assert!(matches!(cache.store(url, b"tiny"), Err(CoverError::Empty)));
        let big = vec![0u8; MIN_IMAGE_BYTES + 8];
        assert!(matches!(
            cache.store(url, &big),
            Err(CoverError::Unsupported)
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn thumbnail_fits_within_plugin_bounds() {
        let png = synthesize_cover_png(1);
        let (w, h, pixels) = render_thumbnail(&png).unwrap();
        assert!(w <= THUMBNAIL_WIDTH);
        assert!(h <= THUMBNAIL_HEIGHT);
        assert_eq!(pixels.len(), w as usize * h as usize);
        // Source 240x360 already fits; no upscale past source size.
        assert!(w <= 240 && h <= 360);
    }
}
