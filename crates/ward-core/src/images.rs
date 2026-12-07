//! Image probing, EXIF orientation handling, lossless JPEG metadata stripping,
//! EXIF-free re-encoding, and thumbnail generation using `image` (mirrors `ward/core/images.py`).

use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::{DynamicImage, GenericImageView, ImageFormat};

use crate::{CoreError, Result};

pub fn quality_max_side(quality: &str) -> u32 {
    match quality {
        "balanced" => 2560,
        "small" => 1280,
        _ => 0,
    }
}

/// Probe an image file: `(mime, width, height)`. Returns `("", 0, 0)` if unreadable.
pub fn probe(path: &Path) -> (String, u32, u32) {
    let Ok(data) = std::fs::read(path) else {
        return (String::new(), 0, 0);
    };
    let Ok(fmt) = image::guess_format(&data) else {
        return (String::new(), 0, 0);
    };
    let mime = fmt.to_mime_type().to_string();
    let Ok(reader) = image::ImageReader::with_format(Cursor::new(&data), fmt).into_dimensions() else {
        return (String::new(), 0, 0);
    };
    let (mut w, mut h) = reader;
    if fmt == ImageFormat::Jpeg {
        let orient = jpeg_orientation(&data);
        if matches!(orient, 5..=8) {
            std::mem::swap(&mut w, &mut h);
        }
    }
    (mime, w, h)
}

/// Extract EXIF orientation tag (0x0112) from JPEG bytes (1 = upright).
pub fn jpeg_orientation(data: &[u8]) -> u16 {
    let n = data.len();
    if n < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return 1;
    }
    let mut i = 2usize;
    while i + 1 < n {
        if data[i] != 0xFF {
            break;
        }
        while i + 1 < n && data[i + 1] == 0xFF {
            i += 1;
        }
        if i + 1 >= n {
            break;
        }
        let marker = data[i + 1];
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            i += 2;
            continue;
        }
        if i + 4 > n {
            break;
        }
        let length = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if length < 2 || i + 2 + length > n {
            break;
        }
        if marker == 0xE1 && length >= 16 && &data[i + 4..i + 10] == b"Exif\0\0" {
            let tiff = &data[i + 10..i + 2 + length];
            if tiff.len() < 8 {
                return 1;
            }
            let le = match &tiff[0..2] {
                b"II" => true,
                b"MM" => false,
                _ => return 1,
            };
            let read_u16 = |b: &[u8]| -> u16 {
                if le {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            };
            let read_u32 = |b: &[u8]| -> u32 {
                if le {
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                } else {
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
                }
            };
            let off = read_u32(&tiff[4..8]) as usize;
            if off + 2 > tiff.len() {
                return 1;
            }
            let count = read_u16(&tiff[off..off + 2]) as usize;
            for k in 0..count {
                let e = off + 2 + 12 * k;
                if e + 12 > tiff.len() {
                    break;
                }
                let tag = read_u16(&tiff[e..e + 2]);
                if tag == 0x0112 {
                    return read_u16(&tiff[e + 8..e + 10]);
                }
            }
            return 1;
        }
        i += 2 + length;
    }
    1
}

/// Losslessly strip EXIF/XMP (APP1), IPTC (APP13), and comments (COM) from JPEG bytes.
pub fn strip_jpeg(data: &[u8]) -> Vec<u8> {
    let n = data.len();
    if n < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(n);
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut i = 2usize;
    while i + 1 < n {
        if data[i] != 0xFF {
            return data.to_vec();
        }
        while i + 1 < n && data[i + 1] == 0xFF {
            i += 1;
        }
        if i + 1 >= n {
            return data.to_vec();
        }
        let marker = data[i + 1];
        if marker == 0xDA {
            out.extend_from_slice(&data[i..]);
            return out;
        }
        if marker == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            return out;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            out.extend_from_slice(&data[i..i + 2]);
            i += 2;
            continue;
        }
        if i + 4 > n {
            return data.to_vec();
        }
        let length = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if length < 2 || i + 2 + length > n {
            return data.to_vec();
        }
        if !matches!(marker, 0xE1 | 0xED | 0xFE) {
            out.extend_from_slice(&data[i..i + 2 + length]);
        }
        i += 2 + length;
    }
    data.to_vec()
}

fn apply_orientation(img: DynamicImage, orient: u16) -> DynamicImage {
    match orient {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// Prepare an image for upload: strip EXIF metadata, apply orientation, optionally resize.
/// Returns `(path_to_upload, is_temporary)`.
pub fn prepare_for_upload(path: &Path, quality: &str, strip: bool) -> Result<(PathBuf, bool)> {
    let (mime, w, h) = probe(path);
    if !mime.starts_with("image/") || matches!(mime.as_str(), "image/gif" | "image/svg+xml") {
        return Ok((path.to_path_buf(), false));
    }
    let max_side = quality_max_side(quality);
    let needs_scale = max_side > 0 && w.max(h) > max_side;
    if !needs_scale && !strip {
        return Ok((path.to_path_buf(), false));
    }
    if !needs_scale
        && !matches!(
            mime.as_str(),
            "image/jpeg" | "image/webp" | "image/tiff" | "image/heic" | "image/heif"
        )
    {
        return Ok((path.to_path_buf(), false));
    }

    if mime == "image/jpeg" && !needs_scale {
        let data = std::fs::read(path)
            .map_err(|e| CoreError::Other(format!("failed to read image: {e}")))?;
        if jpeg_orientation(&data) == 1 {
            let stripped = strip_jpeg(&data);
            let tmp = std::env::temp_dir().join(format!("ward-up-{}.jpg", uuid::Uuid::new_v4().simple()));
            std::fs::write(&tmp, stripped)
                .map_err(|e| CoreError::Other(format!("failed to write stripped image: {e}")))?;
            return Ok((tmp, true));
        }
    }

    let target_side = if max_side > 0 { max_side } else { w.max(h) };
    let tmp = reencode(path, &mime, target_side)?;
    Ok((tmp, true))
}

fn reencode(path: &Path, mime: &str, max_side: u32) -> Result<PathBuf> {
    let data = std::fs::read(path)
        .map_err(|e| CoreError::Other(format!("failed to read image: {e}")))?;
    let mut img = image::load_from_memory(&data)
        .map_err(|e| CoreError::Other(format!("failed to decode image: {e}")))?;
    if mime == "image/jpeg" {
        img = apply_orientation(img, jpeg_orientation(&data));
    }
    let (cw, ch) = img.dimensions();
    if max_side > 0 && cw.max(ch) > max_side {
        img = img.thumbnail(max_side, max_side);
    }
    let keep_png = mime == "image/png";
    let ext = if keep_png { "png" } else { "jpg" };
    let tmp = std::env::temp_dir().join(format!("ward-up-{}.{ext}", uuid::Uuid::new_v4().simple()));
    if keep_png {
        img.save_with_format(&tmp, ImageFormat::Png)
            .map_err(|e| CoreError::Other(format!("PNG encode failed: {e}")))?;
    } else {
        let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
        rgb.save_with_format(&tmp, ImageFormat::Jpeg)
            .map_err(|e| CoreError::Other(format!("JPEG encode failed: {e}")))?;
    }
    Ok(tmp)
}

/// Generate a thumbnail (EXIF-free re-encoded bytes) from a file path.
pub fn thumbnail(path: &Path, max_side: u32, fmt: &str) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    thumbnail_bytes(&data, max_side, fmt)
}

/// Generate a thumbnail (EXIF-free re-encoded bytes) directly from raw image bytes.
pub fn thumbnail_bytes(data: &[u8], max_side: u32, fmt: &str) -> Option<Vec<u8>> {
    let guessed = image::guess_format(data).ok();
    let mut img = image::load_from_memory(data).ok()?;
    if guessed == Some(ImageFormat::Jpeg) {
        img = apply_orientation(img, jpeg_orientation(data));
    }
    if max_side > 0 {
        let (w, h) = img.dimensions();
        if w.max(h) > max_side {
            img = img.thumbnail(max_side, max_side);
        }
    }
    let use_png = fmt == "png" || img.color().has_alpha();
    let mut buf = Cursor::new(Vec::new());
    if use_png {
        img.write_to(&mut buf, ImageFormat::Png).ok()?;
    } else {
        DynamicImage::ImageRgb8(img.to_rgb8())
            .write_to(&mut buf, ImageFormat::Jpeg)
            .ok()?;
    }
    Some(buf.into_inner())
}
