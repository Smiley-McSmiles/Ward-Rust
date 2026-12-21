//! XEP-0392 Consistent Color Generation (version 0.8) and avatar initials
//! (matches `ward/core/colors.py` exactly).

use std::f64::consts::PI;

use sha1::{Digest, Sha1};

const M: [[f64; 3]; 3] = [
    [3.240969941904521, -1.537383177570093, -0.498610760293],
    [-0.96924363628087, 1.87596750150772, 0.041555057407175],
    [0.055630079696993, -0.20397695888897, 1.056971514242878],
];
const REF_U: f64 = 0.19783000664283;
const REF_V: f64 = 0.46831999493879;
const KAPPA: f64 = 903.2962962;
const EPSILON: f64 = 0.0088564516;

/// Compute the XEP-0392 hue angle in `[0, 360)` from SHA-1 of `text`.
pub fn hue_angle(text: &str) -> f64 {
    let digest = Sha1::digest(text.as_bytes());
    let val = u16::from_le_bytes([digest[0], digest[1]]);
    (val as f64) / 65536.0 * 360.0
}

fn bounds(lightness: f64) -> [(f64, f64); 6] {
    let mut out = [(0.0, 0.0); 6];
    let sub1 = (lightness + 16.0).powi(3) / 1_560_896.0;
    let sub2 = if sub1 > EPSILON { sub1 } else { lightness / KAPPA };
    let mut idx = 0;
    for [m1, m2, m3] in M {
        for t in [0.0, 1.0] {
            let top1 = (284_517.0 * m1 - 94_839.0 * m3) * sub2;
            let top2 = (838_422.0 * m3 + 769_860.0 * m2 + 731_718.0 * m1) * lightness * sub2
                - 769_860.0 * t * lightness;
            let bottom = (632_260.0 * m3 - 126_452.0 * m2) * sub2 + 126_452.0 * t;
            out[idx] = (top1 / bottom, top2 / bottom);
            idx += 1;
        }
    }
    out
}

fn max_chroma(lightness: f64, hue: f64) -> f64 {
    let hrad = hue / 360.0 * PI * 2.0;
    let mut best = f64::INFINITY;
    for (slope, intercept) in bounds(lightness) {
        let denom = hrad.sin() - slope * hrad.cos();
        if denom == 0.0 {
            continue;
        }
        let length = intercept / denom;
        if length >= 0.0 {
            best = best.min(length);
        }
    }
    best
}

fn from_linear(c: f64) -> f64 {
    if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// Convert HSLuv (`hue` in `[0,360)`, `saturation` in `[0,100]`, `lightness` in `[0,100]`) to sRGB `(r, g, b)` in `[0.0, 1.0]`.
pub fn hsluv_to_rgb(hue: f64, saturation: f64, lightness: f64) -> (f64, f64, f64) {
    if lightness > 99.999_999_9 {
        return (1.0, 1.0, 1.0);
    }
    if lightness < 1e-8 {
        return (0.0, 0.0, 0.0);
    }
    let chroma = max_chroma(lightness, hue) / 100.0 * saturation;
    let hrad = hue / 360.0 * 2.0 * PI;
    let u = hrad.cos() * chroma;
    let v = hrad.sin() * chroma;
    let y = if lightness > 8.0 {
        ((lightness + 16.0) / 116.0).powi(3)
    } else {
        lightness / KAPPA
    };
    let var_u = u / (13.0 * lightness) + REF_U;
    let var_v = v / (13.0 * lightness) + REF_V;
    let x = -(9.0 * y * var_u) / ((var_u - 4.0) * var_v - var_u * var_v);
    let z = (9.0 * y - 15.0 * var_v * y - var_v * x) / (3.0 * var_v);

    let conv = |row: [f64; 3]| -> f64 {
        from_linear(row[0] * x + row[1] * y + row[2] * z).clamp(0.0, 1.0)
    };
    (conv(M[0]), conv(M[1]), conv(M[2]))
}

/// Consistent XEP-0392 RGB color for `text` (`dark` raises lightness from 50 to 68 for readability).
pub fn rgb(text: &str, dark: bool) -> (f64, f64, f64) {
    hsluv_to_rgb(hue_angle(text), 100.0, if dark { 68.0 } else { 50.0 })
}

/// Consistent XEP-0392 `#rrggbb` hex color for `text`.
pub fn hex_color(text: &str, dark: bool) -> String {
    let (r, g, b) = rgb(text, dark);
    format!(
        "#{:02x}{:02x}{:02x}",
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8
    )
}

/// One or two uppercase letters for avatar placeholders (mirrors `ward/core/colors.py:initials`).
pub fn initials(name: &str) -> String {
    let trimmed = name.trim().trim_start_matches(['@', '#', '!']);
    let cleaned: String = trimmed
        .chars()
        .map(|c| match c {
            '@' | ':' | '.' | '_' => ' ',
            _ => c,
        })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    match words.as_slice() {
        [] => "?".to_string(),
        [w] => w
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_else(|| "?".to_string()),
        [w1, w2, ..] => {
            let mut out = String::new();
            if let Some(c) = w1.chars().next() {
                for uc in c.to_uppercase() {
                    out.push(uc);
                }
            }
            if let Some(c) = w2.chars().next() {
                for uc in c.to_uppercase() {
                    out.push(uc);
                }
            }
            if out.is_empty() { "?".to_string() } else { out }
        }
    }
}
