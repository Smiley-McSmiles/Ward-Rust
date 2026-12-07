use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};

use serde::Serialize;

use crate::error::{PqError, PqResult};
use crate::keys::{
    compute_fingerprint_b64, export_bundle, init_identity, rotate_prekeys, verify_bundle_output,
};
use crate::pqxdh::init_session;
use crate::ratchet::{decrypt_message, encrypt_messages};
use crate::types::{
    ExportBundleOutput, FingerprintOutput, IdentityState, InitIdentityOutput, InitSessionOutput,
    RotatePrekeysOutput, SessionState,
};

#[derive(Serialize)]
struct OkEnvelope<T: Serialize> {
    ok: bool,
    data: T,
}

#[derive(Serialize)]
struct ErrEnvelope<'a> {
    ok: bool,
    error: &'a str,
}

static VERSION_CSTR: &[u8] = b"0.1.0\0";

fn to_cstring_raw(json: String) -> *mut c_char {
    let clean = if json.as_bytes().contains(&0) {
        json.replace('\0', "\\u0000")
    } else {
        json
    };
    match CString::new(clean) {
        Ok(cs) => cs.into_raw(),
        Err(_) => CString::new(r#"{"ok":false,"error":"cstring allocation error"}"#)
            .expect("static valid json")
            .into_raw(),
    }
}

fn ok_json<T: Serialize>(data: T) -> *mut c_char {
    match serde_json::to_string(&OkEnvelope { ok: true, data }) {
        Ok(s) => to_cstring_raw(s),
        Err(e) => err_json(&format!("json serialization error: {e}")),
    }
}

fn err_json(msg: &str) -> *mut c_char {
    let json = serde_json::to_string(&ErrEnvelope {
        ok: false,
        error: msg,
    })
    .unwrap_or_else(|_| r#"{"ok":false,"error":"serialization error"}"#.to_string());
    to_cstring_raw(json)
}

fn ffi_wrap<T: Serialize, F: FnOnce() -> PqResult<T>>(f: F) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(val)) => ok_json(val),
        Ok(Err(e)) => err_json(&e.to_string()),
        Err(_) => err_json("internal panic in ward_pq"),
    }
}

unsafe fn read_cstr<'a>(ptr: *const c_char, name: &str) -> PqResult<&'a str> {
    if ptr.is_null() {
        return Err(PqError::InvalidInput(format!("null pointer for {name}")));
    }
    // SAFETY: Caller guarantees non-null NUL-terminated C string for the call duration.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str()
        .map_err(|e| PqError::InvalidInput(format!("invalid UTF-8 in {name}: {e}")))
}

unsafe fn read_opt_cstr<'a>(ptr: *const c_char, name: &str) -> PqResult<Option<&'a str>> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: Caller guarantees non-null NUL-terminated C string for the call duration.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    let s = cstr
        .to_str()
        .map_err(|e| PqError::InvalidInput(format!("invalid UTF-8 in {name}: {e}")))?;
    if s.is_empty() {
        Ok(None)
    } else {
        Ok(Some(s))
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ward_pq_abi_version() -> u32 {
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn ward_pq_version() -> *const c_char {
    VERSION_CSTR.as_ptr().cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_free_str(ptr: *mut c_char) {
    if !ptr.is_null() {
        // SAFETY: `ptr` was allocated by `CString::into_raw` in this library.
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_fingerprint(
    ik_ed_b64: *const c_char,
    ik_x_b64: *const c_char,
) -> *mut c_char {
    ffi_wrap(|| {
        let ik_ed = unsafe { read_cstr(ik_ed_b64, "ik_ed_b64") }?;
        let ik_x = unsafe { read_cstr(ik_x_b64, "ik_x_b64") }?;
        let fingerprint = compute_fingerprint_b64(ik_ed, ik_x)?;
        Ok(FingerprintOutput { fingerprint })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_init_identity(
    device_id: u32,
    own_jid: *const c_char,
    num_opks: u32,
    num_pqopks: u32,
) -> *mut c_char {
    ffi_wrap(|| {
        let own_jid = unsafe { read_cstr(own_jid, "own_jid") }?;
        let (identity_state, bundle) = init_identity(device_id, own_jid, num_opks, num_pqopks)?;
        Ok(InitIdentityOutput {
            identity_state,
            bundle,
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_rotate_prekeys(
    identity_state_json: *const c_char,
    own_jid: *const c_char,
    min_opks: u32,
    target_opks: u32,
    min_pqopks: u32,
    target_pqopks: u32,
    rotate_spk: bool,
    rotate_pqspk: bool,
) -> *mut c_char {
    ffi_wrap(|| {
        let id_json = unsafe { read_cstr(identity_state_json, "identity_state_json") }?;
        let own_jid = unsafe { read_cstr(own_jid, "own_jid") }?;
        let mut identity_state: IdentityState = serde_json::from_str(id_json)
            .map_err(|e| PqError::InvalidInput(format!("invalid identity_state_json: {e}")))?;
        let (bundle, changed) = rotate_prekeys(
            &mut identity_state,
            own_jid,
            min_opks,
            target_opks,
            min_pqopks,
            target_pqopks,
            rotate_spk,
            rotate_pqspk,
        )?;
        Ok(RotatePrekeysOutput {
            identity_state,
            bundle,
            changed,
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_export_bundle(
    identity_state_json: *const c_char,
    own_jid: *const c_char,
) -> *mut c_char {
    ffi_wrap(|| {
        let id_json = unsafe { read_cstr(identity_state_json, "identity_state_json") }?;
        let own_jid = unsafe { read_cstr(own_jid, "own_jid") }?;
        let identity_state: IdentityState = serde_json::from_str(id_json)
            .map_err(|e| PqError::InvalidInput(format!("invalid identity_state_json: {e}")))?;
        let bundle = export_bundle(&identity_state, own_jid)?;
        Ok(ExportBundleOutput { bundle })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_verify_bundle(
    own_jid: *const c_char,
    peer_jid: *const c_char,
    peer_device_id: u32,
    bundle_json: *const c_char,
) -> *mut c_char {
    ffi_wrap(|| {
        let own_jid = unsafe { read_cstr(own_jid, "own_jid") }?;
        let peer_jid = unsafe { read_cstr(peer_jid, "peer_jid") }?;
        let bundle_json = unsafe { read_cstr(bundle_json, "bundle_json") }?;
        verify_bundle_output(own_jid, peer_jid, peer_device_id, bundle_json)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_init_session(
    identity_state_json: *const c_char,
    own_jid: *const c_char,
    peer_jid: *const c_char,
    peer_device_id: u32,
    peer_bundle_json: *const c_char,
) -> *mut c_char {
    ffi_wrap(|| {
        let id_json = unsafe { read_cstr(identity_state_json, "identity_state_json") }?;
        let own_jid = unsafe { read_cstr(own_jid, "own_jid") }?;
        let peer_jid = unsafe { read_cstr(peer_jid, "peer_jid") }?;
        let peer_bundle_json = unsafe { read_cstr(peer_bundle_json, "peer_bundle_json") }?;
        let identity_state: IdentityState = serde_json::from_str(id_json)
            .map_err(|e| PqError::InvalidInput(format!("invalid identity_state_json: {e}")))?;
        let (session_state, peer_fingerprint) = init_session(
            &identity_state,
            own_jid,
            peer_jid,
            peer_device_id,
            peer_bundle_json,
        )?;
        Ok(InitSessionOutput {
            session_state,
            peer_fingerprint,
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_encrypt(
    identity_state_json: *const c_char,
    sessions_map_json: *const c_char,
    own_jid: *const c_char,
    plaintext_b64: *const c_char,
    targets_json: *const c_char,
) -> *mut c_char {
    ffi_wrap(|| {
        let id_json = unsafe { read_cstr(identity_state_json, "identity_state_json") }?;
        let sessions_json = unsafe { read_cstr(sessions_map_json, "sessions_map_json") }?;
        let own_jid = unsafe { read_cstr(own_jid, "own_jid") }?;
        let plaintext_b64 = unsafe { read_cstr(plaintext_b64, "plaintext_b64") }?;
        let targets_json = unsafe { read_cstr(targets_json, "targets_json") }?;
        let identity_state: IdentityState = serde_json::from_str(id_json)
            .map_err(|e| PqError::InvalidInput(format!("invalid identity_state_json: {e}")))?;
        encrypt_messages(
            &identity_state,
            sessions_json,
            own_jid,
            plaintext_b64,
            targets_json,
        )
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ward_pq_decrypt(
    identity_state_json: *const c_char,
    session_state_or_null: *const c_char,
    own_jid: *const c_char,
    sender_jid: *const c_char,
    sender_device_id: u32,
    kex: *const c_char,
    envelope_b64: *const c_char,
    payload_b64_or_null: *const c_char,
) -> *mut c_char {
    ffi_wrap(|| {
        let id_json = unsafe { read_cstr(identity_state_json, "identity_state_json") }?;
        let sess_opt_str = unsafe { read_opt_cstr(session_state_or_null, "session_state_or_null") }?;
        let own_jid = unsafe { read_cstr(own_jid, "own_jid") }?;
        let sender_jid = unsafe { read_cstr(sender_jid, "sender_jid") }?;
        let kex = unsafe { read_cstr(kex, "kex") }?;
        let envelope_b64 = unsafe { read_cstr(envelope_b64, "envelope_b64") }?;
        let payload_b64_opt = unsafe { read_opt_cstr(payload_b64_or_null, "payload_b64_or_null") }?;

        let mut identity_state: IdentityState = serde_json::from_str(id_json)
            .map_err(|e| PqError::InvalidInput(format!("invalid identity_state_json: {e}")))?;
        let session_opt: Option<SessionState> = match sess_opt_str {
            None => None,
            Some("null") => None,
            Some(s) => Some(
                serde_json::from_str(s)
                    .map_err(|e| PqError::InvalidInput(format!("invalid session_state_json: {e}")))?,
            ),
        };

        decrypt_message(
            &mut identity_state,
            session_opt,
            own_jid,
            sender_jid,
            sender_device_id,
            kex,
            envelope_b64,
            payload_b64_opt,
        )
    })
}
