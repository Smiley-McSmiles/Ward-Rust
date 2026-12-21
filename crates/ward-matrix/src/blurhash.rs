//! Pure-Rust `xyz.amorgan.blurhash` -> RGBA decoder (no external dependencies).

use crate::{MatrixError, Result};

const BASE83_CHARS: &[u8; 83] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz#$%*+,-.:;=?@[]^_{|}~";

fn decode83(s: &str) -> Result<u32> {
    let mut val = 0u32;
    for b in s.bytes() {
        let digit = BASE83_CHARS
            .iter()
            .position(|&c| c == b)
            .ok_or_else(|| MatrixError::Serialization(format!("invalid base83 char in blurhash: {}", b as char)))?;
        val = val
            .checked_mul(83)
            .and_then(|v| v.checked_add(digit as u32))
            .ok_or_else(|| MatrixError::Serialization("blurhash base83 overflow".to_string()))?;
    }
    Ok(val)
}

fn srgb_to_linear(value: u32) -> f32 {
    let v = (value as f32) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> u8 {
    let v = value.clamp(0.0, 1.0);
    let srgb = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

fn sign_pow(value: f32, exp: f32) -> f32 {
    value.abs().powf(exp).copysign(value)
}

fn decode_dc(value: u32) -> [f32; 3] {
    [
        srgb_to_linear(value >> 16),
        srgb_to_linear((value >> 8) & 255),
        srgb_to_linear(value & 255),
    ]
}

fn decode_ac(value: u32, maximum_value: f32) -> [f32; 3] {
    let quant_r = (value / (19 * 19)) as f32;
    let quant_g = ((value / 19) % 19) as f32;
    let quant_b = (value % 19) as f32;
    [
        sign_pow((quant_r - 9.0) / 9.0, 2.0) * maximum_value,
        sign_pow((quant_g - 9.0) / 9.0, 2.0) * maximum_value,
        sign_pow((quant_b - 9.0) / 9.0, 2.0) * maximum_value,
    ]
}

/// Decode a `xyz.amorgan.blurhash` string into tightly packed RGBA8 pixels (`width * height * 4`).
pub fn decode_blurhash(blurhash: &str, width: u32, height: u32, punch: f32) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(MatrixError::Serialization(
            "blurhash target width and height must be > 0".to_string(),
        ));
    }
    if !blurhash.is_ascii() || blurhash.len() < 6 {
        return Err(MatrixError::Serialization(
            "blurhash must be at least 6 ASCII characters".to_string(),
        ));
    }

    let size_flag = decode83(&blurhash[0..1])?;
    let num_y = ((size_flag / 9) + 1) as usize;
    let num_x = ((size_flag % 9) + 1) as usize;

    let expected_len = 4 + 2 * num_x * num_y;
    if blurhash.len() != expected_len {
        return Err(MatrixError::Serialization(format!(
            "invalid blurhash length: expected {expected_len}, got {}",
            blurhash.len()
        )));
    }

    let quantised_max = decode83(&blurhash[1..2])?;
    let maximum_value = ((quantised_max + 1) as f32) / 166.0;

    let mut colors = Vec::with_capacity(num_x * num_y);
    colors.push(decode_dc(decode83(&blurhash[2..6])?));
    for i in 1..(num_x * num_y) {
        let start = 4 + i * 2;
        let val = decode83(&blurhash[start..start + 2])?;
        colors.push(decode_ac(val, maximum_value * punch));
    }

    let w = width as usize;
    let h = height as usize;
    let mut rgba = Vec::with_capacity(w * h * 4);

    let mut cos_x = Vec::with_capacity(w * num_x);
    for x in 0..w {
        for i in 0..num_x {
            cos_x.push((std::f32::consts::PI * (x as f32) * (i as f32) / (w as f32)).cos());
        }
    }
    let mut cos_y = Vec::with_capacity(h * num_y);
    for y in 0..h {
        for j in 0..num_y {
            cos_y.push((std::f32::consts::PI * (y as f32) * (j as f32) / (h as f32)).cos());
        }
    }

    for y in 0..h {
        let cy_row = &cos_y[y * num_y..(y + 1) * num_y];
        for x in 0..w {
            let cx_row = &cos_x[x * num_x..(x + 1) * num_x];
            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;

            for (j, &cy) in cy_row.iter().enumerate() {
                for (i, &cx) in cx_row.iter().enumerate() {
                    let basis = cx * cy;
                    let c = colors[j * num_x + i];
                    r += c[0] * basis;
                    g += c[1] * basis;
                    b += c[2] * basis;
                }
            }

            rgba.push(linear_to_srgb(r));
            rgba.push(linear_to_srgb(g));
            rgba.push(linear_to_srgb(b));
            rgba.push(255);
        }
    }

    Ok(rgba)
}
