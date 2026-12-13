//! QR modules for the WeRead confirm URL, drawn onto a tv6 Surface.

use qrcode::QrCode;
use tv6_ui::{tone, Surface};

#[derive(Debug, Clone)]
pub struct QrBitmap {
    pub modules: usize,
    pub pixels: Vec<u8>, // 0 = ink, 255 = paper, row-major modules
}

impl QrBitmap {
    pub fn encode(text: &str) -> Result<Self, String> {
        let code = QrCode::new(text.as_bytes()).map_err(|e| format!("qr: {e}"))?;
        let width = code.width();
        let colors = code.to_colors();
        let pixels = colors
            .iter()
            .map(|c| if *c == qrcode::Color::Dark { 0u8 } else { 255u8 })
            .collect();
        Ok(Self {
            modules: width,
            pixels,
        })
    }
}

/// Blit a QR code into `surface`, centered in the content band, with a quiet zone.
pub fn blit_qr(surface: &mut Surface, qr: &QrBitmap, top: i32, bottom: i32) {
    if qr.modules == 0 {
        return;
    }
    let avail_w = surface.width as i32 - 40;
    let avail_h = (bottom - top).max(8);
    let max_side = avail_w.min(avail_h);
    let scale = (max_side / qr.modules as i32).max(1);
    let side = scale * qr.modules as i32;
    let x0 = ((surface.width as i32) - side) / 2;
    let y0 = top + ((avail_h - side) / 2).max(0);
    surface.fill_rect(x0 - 8, y0 - 8, side + 16, side + 16, tone::PAPER);
    for y in 0..qr.modules {
        for x in 0..qr.modules {
            let ink = qr.pixels[y * qr.modules + x] < 128;
            if ink {
                surface.fill_rect(
                    x0 + x as i32 * scale,
                    y0 + y as i32 * scale,
                    scale,
                    scale,
                    tone::INK,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tv6_ui::VISION6_METRICS;

    #[test]
    fn qr_encodes_confirm_url() {
        let qr = QrBitmap::encode("https://weread.qq.com/web/confirm?uid=mock-uid").unwrap();
        assert!(qr.modules >= 21);
        assert_eq!(qr.pixels.len(), qr.modules * qr.modules);
        assert!(qr.pixels.iter().any(|p| *p == 0));
        let mut surface = Surface::new(
            VISION6_METRICS.width as usize,
            VISION6_METRICS.height as usize,
        );
        surface.fill_rect(0, 0, surface.width as i32, surface.height as i32, tone::PAPER);
        blit_qr(&mut surface, &qr, 200, 1400);
        assert!(surface.pixels.iter().any(|p| *p == tone::INK));
    }
}
