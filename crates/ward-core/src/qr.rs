//! QR code generation (matrix, SVG, PNG) using `qrcode` + `image` (mirrors `ward/qr.py`).

use image::{ImageBuffer, Luma};
use qrcode::{Color, EcLevel, QrCode};
use ward_storage::models::Protocol;
use ward_storage::util::bare_jid;

use crate::{CoreError, Result};

/// Returns true if `id` looks like a Matrix user ID (`@local:server`).
pub fn is_matrix_user_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed.starts_with('@') && trimmed.contains(':')
}

/// Build the canonical shareable URI for an account (`https://matrix.to/#/@user:server` or `xmpp:jid`).
pub fn share_account_uri(protocol: Protocol, account_id: &str) -> String {
    match protocol {
        Protocol::Matrix => format!("https://matrix.to/#/{}", account_id.trim()),
        Protocol::Xmpp => format!("xmpp:{}", bare_jid(account_id)),
    }
}

/// Generate a boolean QR code matrix (`true` = dark module) at error correction level M.
pub fn qr_matrix(text: &str) -> Result<Vec<Vec<bool>>> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M)
        .map_err(|e| CoreError::Other(format!("QR encoding failed: {e}")))?;
    let w = code.width();
    let colors = code.to_colors();
    let mut rows = Vec::with_capacity(w);
    for y in 0..w {
        let mut row = Vec::with_capacity(w);
        for x in 0..w {
            row.push(colors[y * w + x] == Color::Dark);
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Render a QR code as an SVG string with quiet zone.
pub fn qr_svg(text: &str, module_px: u32, quiet_zone: u32) -> Result<String> {
    let matrix = qr_matrix(text)?;
    let n = matrix.len() as u32;
    let total = (n + quiet_zone * 2) * module_px;
    let mut path = String::new();
    for (y, row) in matrix.iter().enumerate() {
        for (x, &dark) in row.iter().enumerate() {
            if dark {
                let px = (x as u32 + quiet_zone) * module_px;
                let py = (y as u32 + quiet_zone) * module_px;
                use std::fmt::Write as _;
                let _ = write!(path, "M{px},{py}h{module_px}v{module_px}h-{module_px}z");
            }
        }
    }
    Ok(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {total} {total}" shape-rendering="crispEdges"><rect width="100%" height="100%" fill="#ffffff"/><path d="{path}" fill="#000000"/></svg>"##
    ))
}

/// Render a QR code as PNG bytes.
pub fn qr_png(text: &str, module_px: u32, quiet_zone: u32) -> Result<Vec<u8>> {
    let matrix = qr_matrix(text)?;
    let n = matrix.len() as u32;
    let total = (n + quiet_zone * 2) * module_px;
    let mut img: ImageBuffer<Luma<u8>, Vec<u8>> = ImageBuffer::from_pixel(total, total, Luma([255u8]));
    for (y, row) in matrix.iter().enumerate() {
        for (x, &dark) in row.iter().enumerate() {
            if dark {
                let bx = (x as u32 + quiet_zone) * module_px;
                let by = (y as u32 + quiet_zone) * module_px;
                for dy in 0..module_px {
                    for dx in 0..module_px {
                        img.put_pixel(bx + dx, by + dy, Luma([0u8]));
                    }
                }
            }
        }
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|e| CoreError::Other(format!("QR PNG encode failed: {e}")))?;
    Ok(buf.into_inner())
}
