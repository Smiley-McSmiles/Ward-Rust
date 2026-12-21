//! Matrix Canonical JSON (RFC 8785 / Matrix Spec Appendix 3.1) and Ed25519
//! event/key signing & verification.

use crate::{MatrixError, Result};
use serde_json::Value;
use std::collections::BTreeMap;

/// Serialize a `serde_json::Value` into Matrix Canonical JSON:
/// - Object keys sorted lexicographically by UTF-8 byte order
/// - No insignificant whitespace
/// - Minimal string escaping
/// - Integers only (no non-finite floats)
pub fn to_canonical_json(value: &Value) -> Result<String> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(MatrixError::Crypto(
                        "non-finite float in canonical JSON".into(),
                    ));
                }
                if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                    out.push_str(&(f as i64).to_string());
                } else {
                    out.push_str(&n.to_string());
                }
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_canonical_str(s, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut sorted: BTreeMap<&str, &Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), v);
            }
            out.push('{');
            for (i, (k, v)) in sorted.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_str(k, out);
                out.push(':');
                write_canonical(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_canonical_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Produce the canonical JSON bytes for signing/verifying a Matrix JSON object
/// (with `signatures` and `unsigned` stripped).
pub fn signable_canonical_bytes(obj: &Value) -> Result<Vec<u8>> {
    let mut cloned = obj.clone();
    if let Some(map) = cloned.as_object_mut() {
        map.remove("signatures");
        map.remove("unsigned");
    }
    Ok(to_canonical_json(&cloned)?.into_bytes())
}

/// Sign a Matrix JSON object in-place under `signatures[signer_id][key_id]`
/// using a `vodozemac::Ed25519SecretKey`.
pub(crate) fn sign_json_with_vodozemac(
    obj: &mut Value,
    secret_key: &vodozemac::Ed25519SecretKey,
    signer_id: &str,
    key_id: &str,
) -> Result<()> {
    let bytes = signable_canonical_bytes(obj)?;
    let sig = secret_key.sign(&bytes);
    let sig_b64 = sig.to_base64();

    let map = obj
        .as_object_mut()
        .ok_or_else(|| MatrixError::Crypto("signable JSON must be an object".into()))?;
    let sigs = map
        .entry("signatures")
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .ok_or_else(|| MatrixError::Crypto("signatures field is not an object".into()))?;
    let entity_sigs = sigs
        .entry(signer_id.to_string())
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .ok_or_else(|| MatrixError::Crypto("entity signatures field is not an object".into()))?;
    entity_sigs.insert(key_id.to_string(), Value::String(sig_b64));
    Ok(())
}

/// Verify an Ed25519 signature in `obj["signatures"][signer_id][key_id]`
/// against a base64-encoded Ed25519 public key.
pub fn verify_json_signature(
    obj: &Value,
    signer_id: &str,
    key_id: &str,
    public_key_b64: &str,
) -> Result<()> {
    let sig_b64 = obj["signatures"][signer_id][key_id]
        .as_str()
        .ok_or_else(|| {
            MatrixError::Crypto(format!("missing signature for {signer_id} / {key_id}"))
        })?;
    let pk = vodozemac::Ed25519PublicKey::from_base64(public_key_b64)
        .map_err(|e| MatrixError::Crypto(format!("invalid Ed25519 public key: {e}")))?;
    let sig = vodozemac::Ed25519Signature::from_base64(sig_b64)
        .map_err(|e| MatrixError::Crypto(format!("invalid Ed25519 signature: {e}")))?;
    let bytes = signable_canonical_bytes(obj)?;
    pk.verify(&bytes, &sig)
        .map_err(|e| MatrixError::Crypto(format!("signature verification failed: {e}")))
}
