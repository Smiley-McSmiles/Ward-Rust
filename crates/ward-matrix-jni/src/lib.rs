pub mod client;
pub mod sqlite_store;

use client::{JniMatrixClient, err_json};
use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jdouble, jint, jlong, jstring};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

fn jstr(env: &mut JNIEnv, s: &JString) -> String {
    if s.is_null() {
        return String::new();
    }
    env.get_string(s)
        .map(|js| js.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn to_jstring(env: &mut JNIEnv, s: &str) -> jstring {
    match env.new_string(s) {
        Ok(js) => js.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn with_client<F>(env: &mut JNIEnv, handle: jlong, f: F) -> jstring
where
    F: FnOnce(Arc<JniMatrixClient>) -> String,
{
    let out = match catch_unwind(AssertUnwindSafe(|| match client::get_client(handle) {
        Some(c) => f(c),
        None => err_json("Invalid or destroyed Matrix client handle"),
    })) {
        Ok(s) => s,
        Err(_) => err_json("Native panic in ward-matrix-jni"),
    };
    to_jstring(env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeCreateClient(
    mut env: JNIEnv,
    _cls: JClass,
    config_json: JString,
) -> jlong {
    let cfg = jstr(&mut env, &config_json);
    catch_unwind(AssertUnwindSafe(|| client::create_client(&cfg))).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDestroyClient(
    _env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| client::destroy_client(handle)));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDiscoverServer(
    mut env: JNIEnv,
    _cls: JClass,
    server_name: JString,
) -> jstring {
    let sn = jstr(&mut env, &server_name);
    let out = catch_unwind(AssertUnwindSafe(|| client::discover_server_json(&sn)))
        .unwrap_or_else(|_| err_json("Native panic in discoverServer"));
    to_jstring(&mut env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeLoginPassword(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    username: JString,
    password: JString,
) -> jstring {
    let u = jstr(&mut env, &username);
    let p = jstr(&mut env, &password);
    with_client(&mut env, handle, |c| c.login_password(&u, &p))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeStartOidcAuth(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    redirect_uri: JString,
) -> jstring {
    let r = jstr(&mut env, &redirect_uri);
    with_client(&mut env, handle, |c| c.start_oidc_auth(&r))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeFinishOidcAuth(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    callback_url: JString,
    state: JString,
    code_verifier: JString,
) -> jstring {
    let cb = jstr(&mut env, &callback_url);
    let st = jstr(&mut env, &state);
    let cv = jstr(&mut env, &code_verifier);
    with_client(&mut env, handle, |c| c.finish_oidc_auth(&cb, &st, &cv))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSyncOnce(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    since_token: JString,
    timeout_ms: jlong,
) -> jstring {
    let since = jstr(&mut env, &since_token);
    with_client(&mut env, handle, |c| c.sync_once(&since, timeout_ms))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeBackfillRoom(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    from_token: JString,
    limit: jint,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let from = jstr(&mut env, &from_token);
    with_client(&mut env, handle, |c| c.backfill_room(&rid, &from, limit))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendMessage(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    body: JString,
    html_body: JString,
    reply_to_event_id: JString,
    thread_root_id: JString,
    msg_type: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let b = jstr(&mut env, &body);
    let hb = jstr(&mut env, &html_body);
    let rpl = jstr(&mut env, &reply_to_event_id);
    let thr = jstr(&mut env, &thread_root_id);
    let mt = jstr(&mut env, &msg_type);
    with_client(&mut env, handle, |c| {
        c.send_message(&rid, &b, &hb, &rpl, &thr, &mt)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendEdit(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    target_event_id: JString,
    new_body: JString,
    new_html_body: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let tid = jstr(&mut env, &target_event_id);
    let nb = jstr(&mut env, &new_body);
    let nhb = jstr(&mut env, &new_html_body);
    with_client(&mut env, handle, |c| c.send_edit(&rid, &tid, &nb, &nhb))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendReaction(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    target_event_id: JString,
    emoji: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let tid = jstr(&mut env, &target_event_id);
    let em = jstr(&mut env, &emoji);
    with_client(&mut env, handle, |c| c.send_reaction(&rid, &tid, &em))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRedactEvent(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    target_event_id: JString,
    reason: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let tid = jstr(&mut env, &target_event_id);
    let rsn = jstr(&mut env, &reason);
    with_client(&mut env, handle, |c| c.redact_event(&rid, &tid, &rsn))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendTyping(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    typing: jboolean,
    timeout_ms: jlong,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| {
        c.send_typing(&rid, typing != 0, timeout_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendReadReceipt(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let eid = jstr(&mut env, &event_id);
    with_client(&mut env, handle, |c| c.send_read_receipt(&rid, &eid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeUploadMedia(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    file_path: JString,
    mime_type: JString,
    filename: JString,
    encrypt: jboolean,
) -> jstring {
    let fp = jstr(&mut env, &file_path);
    let mt = jstr(&mut env, &mime_type);
    let fnm = jstr(&mut env, &filename);
    with_client(&mut env, handle, |c| {
        c.upload_media(&fp, &mt, &fnm, encrypt != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDownloadMedia(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    mxc_url: JString,
    dest_path: JString,
    encrypted_file_json: JString,
) -> jstring {
    let mxc = jstr(&mut env, &mxc_url);
    let dst = jstr(&mut env, &dest_path);
    let ef = jstr(&mut env, &encrypted_file_json);
    with_client(&mut env, handle, |c| c.download_media(&mxc, &dst, &ef))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeJoinRoom(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id_or_alias: JString,
) -> jstring {
    let r = jstr(&mut env, &room_id_or_alias);
    with_client(&mut env, handle, |c| c.join_room(&r))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeLeaveRoom(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
) -> jstring {
    let r = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.leave_room(&r))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeCreateRoom(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    request_json: JString,
) -> jstring {
    let req = jstr(&mut env, &request_json);
    with_client(&mut env, handle, |c| c.create_room(&req))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeInviteUser(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    user_id: JString,
) -> jstring {
    let r = jstr(&mut env, &room_id);
    let u = jstr(&mut env, &user_id);
    with_client(&mut env, handle, |c| c.invite_user(&r, &u))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeQueryDevices(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
) -> jstring {
    let u = jstr(&mut env, &user_id);
    with_client(&mut env, handle, |c| c.query_devices(&u))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeStartSasVerification(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
    device_id: JString,
) -> jstring {
    let u = jstr(&mut env, &user_id);
    let d = jstr(&mut env, &device_id);
    with_client(&mut env, handle, |c| c.start_sas_verification(&u, &d))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeConfirmSasVerification(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    transaction_id: JString,
) -> jstring {
    let tx = jstr(&mut env, &transaction_id);
    with_client(&mut env, handle, |c| c.confirm_sas_verification(&tx))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeCancelVerification(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    transaction_id: JString,
    reason: JString,
) -> jstring {
    let tx = jstr(&mut env, &transaction_id);
    let r = jstr(&mut env, &reason);
    with_client(&mut env, handle, |c| c.cancel_verification(&tx, &r))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeUnlockRecoveryKey(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    recovery_key_or_passphrase: JString,
) -> jstring {
    let k = jstr(&mut env, &recovery_key_or_passphrase);
    with_client(&mut env, handle, |c| c.unlock_recovery_key(&k))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetupRecoveryKey(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    passphrase: JString,
) -> jstring {
    let p = jstr(&mut env, &passphrase);
    with_client(&mut env, handle, |c| c.setup_recovery_key(&p))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRestoreKeyBackup(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.restore_key_backup())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeExportRoomKeys(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    passphrase: JString,
    dest_path: JString,
) -> jstring {
    let p = jstr(&mut env, &passphrase);
    let d = jstr(&mut env, &dest_path);
    with_client(&mut env, handle, |c| c.export_room_keys(&p, &d))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeImportRoomKeys(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    passphrase: JString,
    src_path: JString,
) -> jstring {
    let p = jstr(&mut env, &passphrase);
    let s = jstr(&mut env, &src_path);
    with_client(&mut env, handle, |c| c.import_room_keys(&p, &s))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetPusher(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    pusher_json: JString,
) -> jstring {
    let p = jstr(&mut env, &pusher_json);
    with_client(&mut env, handle, |c| c.set_pusher(&p))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetTurnServer(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.get_turn_server())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendToDevice(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    event_type: JString,
    messages_json: JString,
) -> jstring {
    let et = jstr(&mut env, &event_type);
    let m = jstr(&mut env, &messages_json);
    with_client(&mut env, handle, |c| c.send_to_device(&et, &m))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendStateEvent(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_type: JString,
    state_key: JString,
    content_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let et = jstr(&mut env, &event_type);
    let sk = jstr(&mut env, &state_key);
    let cj = jstr(&mut env, &content_json);
    with_client(&mut env, handle, |c| {
        c.send_state_event(&rid, &et, &sk, &cj)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetLivekitToken(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    service_url: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let url = jstr(&mut env, &service_url);
    with_client(&mut env, handle, |c| c.get_livekit_token(&rid, &url))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeEncryptionDiagnostics(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.encryption_diagnostics())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminDetectCapabilities(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.admin_detect_capabilities())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminListRegistrationTokens(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    valid_only: jboolean,
) -> jstring {
    with_client(&mut env, handle, |c| {
        c.admin_list_registration_tokens(valid_only != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminCreateRegistrationToken(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    request_json: JString,
) -> jstring {
    let rj = jstr(&mut env, &request_json);
    with_client(&mut env, handle, |c| {
        c.admin_create_registration_token(&rj)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminDeleteRegistrationToken(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    token: JString,
) -> jstring {
    let tok = jstr(&mut env, &token);
    with_client(&mut env, handle, |c| c.admin_delete_registration_token(&tok))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminListUsers(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    search: JString,
    limit: jint,
    from: JString,
) -> jstring {
    let s = jstr(&mut env, &search);
    let f = jstr(&mut env, &from);
    with_client(&mut env, handle, |c| c.admin_list_users(&s, limit, &f))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminWhoisUser(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
) -> jstring {
    let uid = jstr(&mut env, &user_id);
    with_client(&mut env, handle, |c| c.admin_whois_user(&uid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminUpsertUser(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
    request_json: JString,
) -> jstring {
    let uid = jstr(&mut env, &user_id);
    let rj = jstr(&mut env, &request_json);
    with_client(&mut env, handle, |c| c.admin_upsert_user(&uid, &rj))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminDeactivateUser(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
    erase: jboolean,
) -> jstring {
    let uid = jstr(&mut env, &user_id);
    with_client(&mut env, handle, |c| {
        c.admin_deactivate_user(&uid, erase != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminResetPassword(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
    new_password: JString,
    logout_devices: jboolean,
) -> jstring {
    let uid = jstr(&mut env, &user_id);
    let np = jstr(&mut env, &new_password);
    with_client(&mut env, handle, |c| {
        c.admin_reset_password(&uid, &np, logout_devices != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminListRooms(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    search: JString,
    limit: jint,
    from: JString,
) -> jstring {
    let s = jstr(&mut env, &search);
    let f = jstr(&mut env, &from);
    with_client(&mut env, handle, |c| c.admin_list_rooms(&s, limit, &f))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminDeleteRoom(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    request_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let rj = jstr(&mut env, &request_json);
    with_client(&mut env, handle, |c| c.admin_delete_room(&rid, &rj))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminMakeRoomAdmin(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    user_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let uid = jstr(&mut env, &user_id);
    with_client(&mut env, handle, |c| c.admin_make_room_admin(&rid, &uid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminSendServerNotice(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
    body: JString,
) -> jstring {
    let uid = jstr(&mut env, &user_id);
    let b = jstr(&mut env, &body);
    with_client(&mut env, handle, |c| c.admin_send_server_notice(&uid, &b))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminPurgeMediaCache(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    before_ts_ms: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.admin_purge_media_cache(before_ts_ms))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminListFederationDestinations(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    limit: jint,
    from: JString,
) -> jstring {
    let f = jstr(&mut env, &from);
    with_client(&mut env, handle, |c| {
        c.admin_list_federation_destinations(limit, &f)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdminSendRoomCommand(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    admin_room_id: JString,
    command: JString,
) -> jstring {
    let rid = jstr(&mut env, &admin_room_id);
    let cmd = jstr(&mut env, &command);
    with_client(&mut env, handle, |c| c.admin_send_room_command(&rid, &cmd))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeListDevices(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.list_devices())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRenameDevice(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    device_id: JString,
    display_name: JString,
) -> jstring {
    let did = jstr(&mut env, &device_id);
    let dn = jstr(&mut env, &display_name);
    with_client(&mut env, handle, |c| c.rename_device(&did, &dn))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDeleteDevices(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    device_ids_json: JString,
    password: JString,
) -> jstring {
    let ids = jstr(&mut env, &device_ids_json);
    let pw = jstr(&mut env, &password);
    with_client(&mut env, handle, |c| c.delete_devices(&ids, &pw))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetIgnoredUsers(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.get_ignored_users())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetIgnoredUsers(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_ids_json: JString,
) -> jstring {
    let uids = jstr(&mut env, &user_ids_json);
    with_client(&mut env, handle, |c| c.set_ignored_users(&uids))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAddSpaceChild(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    space_id: JString,
    child_room_id: JString,
    via_json: JString,
    suggested: jboolean,
) -> jstring {
    let sid = jstr(&mut env, &space_id);
    let cid = jstr(&mut env, &child_room_id);
    let vj = jstr(&mut env, &via_json);
    with_client(&mut env, handle, |c| {
        c.add_space_child(&sid, &cid, &vj, suggested != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRemoveSpaceChild(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    space_id: JString,
    child_room_id: JString,
) -> jstring {
    let sid = jstr(&mut env, &space_id);
    let cid = jstr(&mut env, &child_room_id);
    with_client(&mut env, handle, |c| c.remove_space_child(&sid, &cid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeChangePassword(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    old_password: JString,
    new_password: JString,
    logout_devices: jboolean,
) -> jstring {
    let op = jstr(&mut env, &old_password);
    let np = jstr(&mut env, &new_password);
    with_client(&mut env, handle, |c| {
        c.change_password(&op, &np, logout_devices != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeUpdateProfile(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    display_name: JString,
    avatar_file_path: JString,
    avatar_mime_type: JString,
) -> jstring {
    let dn = jstr(&mut env, &display_name);
    let ap = jstr(&mut env, &avatar_file_path);
    let am = jstr(&mut env, &avatar_mime_type);
    with_client(&mut env, handle, |c| c.update_profile(&dn, &ap, &am))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetOrCreateSavedMessagesRoom(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.get_or_create_saved_messages_room())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeLogoutDevice(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    all_devices: jboolean,
) -> jstring {
    with_client(&mut env, handle, |c| c.logout_device(all_devices != 0))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSearchUserDirectory(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    query: JString,
    limit: jint,
) -> jstring {
    let q = jstr(&mut env, &query);
    with_client(&mut env, handle, |c| c.search_user_directory(&q, limit))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeListPublicRooms(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    server: JString,
    search: JString,
    limit: jint,
) -> jstring {
    let srv = jstr(&mut env, &server);
    let s = jstr(&mut env, &search);
    with_client(&mut env, handle, |c| c.list_public_rooms(&srv, &s, limit))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeCreateDm(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
) -> jstring {
    let uid = jstr(&mut env, &user_id);
    with_client(&mut env, handle, |c| c.create_dm(&uid))
}

// ---- Wave 1 Element Matrix Parity: Polls, Threads, Pinned ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendPollStart(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    question: JString,
    answers_json: JString,
    kind: JString,
    max_selections: jint,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let q = jstr(&mut env, &question);
    let ans = jstr(&mut env, &answers_json);
    let k = jstr(&mut env, &kind);
    with_client(&mut env, handle, |c| {
        c.send_poll_start(&rid, &q, &ans, &k, max_selections)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendPollResponse(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    poll_event_id: JString,
    answer_ids_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let peid = jstr(&mut env, &poll_event_id);
    let aids = jstr(&mut env, &answer_ids_json);
    with_client(&mut env, handle, |c| {
        c.send_poll_response(&rid, &peid, &aids)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendPollEnd(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    poll_event_id: JString,
    text: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let peid = jstr(&mut env, &poll_event_id);
    let t = jstr(&mut env, &text);
    with_client(&mut env, handle, |c| c.send_poll_end(&rid, &peid, &t))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetThreads(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    from_token: JString,
    limit: jint,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let ft = jstr(&mut env, &from_token);
    with_client(&mut env, handle, |c| c.get_threads(&rid, &ft, limit))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendThreadReply(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    thread_root_id: JString,
    body: JString,
    html_body: JString,
    reply_to_event_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let trid = jstr(&mut env, &thread_root_id);
    let b = jstr(&mut env, &body);
    let hb = jstr(&mut env, &html_body);
    let rpl = jstr(&mut env, &reply_to_event_id);
    with_client(&mut env, handle, |c| {
        c.send_thread_reply(&rid, &trid, &b, &hb, &rpl)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendThreadReadReceipt(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    thread_id: JString,
    event_id: JString,
    receipt_type: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let tid = jstr(&mut env, &thread_id);
    let eid = jstr(&mut env, &event_id);
    let rt = jstr(&mut env, &receipt_type);
    with_client(&mut env, handle, |c| {
        c.send_thread_read_receipt(&rid, &tid, &eid, &rt)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetPinnedEvents(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_ids_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let eids = jstr(&mut env, &event_ids_json);
    with_client(&mut env, handle, |c| c.set_pinned_events(&rid, &eids))
}

// ---- Wave 1 Element Matrix Parity: Room Settings & Moderation ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeUpdatePowerLevels(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    patch_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let pj = jstr(&mut env, &patch_json);
    with_client(&mut env, handle, |c| c.update_power_levels(&rid, &pj))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetRoomAvatar(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    mxc_url: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let url = jstr(&mut env, &mxc_url);
    with_client(&mut env, handle, |c| c.set_room_avatar(&rid, &url))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetJoinRules(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    join_rule: JString,
    allow_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let jr = jstr(&mut env, &join_rule);
    let aj = jstr(&mut env, &allow_json);
    with_client(&mut env, handle, |c| c.set_join_rules(&rid, &jr, &aj))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetHistoryVisibility(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    visibility: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let vis = jstr(&mut env, &visibility);
    with_client(&mut env, handle, |c| c.set_history_visibility(&rid, &vis))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetGuestAccess(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    guest_access: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let ga = jstr(&mut env, &guest_access);
    with_client(&mut env, handle, |c| c.set_guest_access(&rid, &ga))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativePutRoomAlias(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_alias: JString,
    room_id: JString,
) -> jstring {
    let ra = jstr(&mut env, &room_alias);
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.put_room_alias(&ra, &rid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDeleteRoomAlias(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_alias: JString,
) -> jstring {
    let ra = jstr(&mut env, &room_alias);
    with_client(&mut env, handle, |c| c.delete_room_alias(&ra))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetCanonicalAndAltAliases(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    alias: JString,
    alt_aliases_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let al = jstr(&mut env, &alias);
    let aal = jstr(&mut env, &alt_aliases_json);
    with_client(&mut env, handle, |c| {
        c.set_canonical_and_alt_aliases(&rid, &al, &aal)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetRoomDirectoryVisibility(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    visibility: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let vis = jstr(&mut env, &visibility);
    with_client(&mut env, handle, |c| {
        c.set_room_directory_visibility(&rid, &vis)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetBannedMembers(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.get_banned_members(&rid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetKnockingMembers(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.get_knocking_members(&rid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetServerAcl(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    allow_json: JString,
    deny_json: JString,
    allow_ip_literals: jboolean,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let aj = jstr(&mut env, &allow_json);
    let dj = jstr(&mut env, &deny_json);
    with_client(&mut env, handle, |c| {
        c.set_server_acl(&rid, &aj, &dj, allow_ip_literals != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetRoomMemberProfile(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    user_id: JString,
    display_name: JString,
    avatar_url: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let uid = jstr(&mut env, &user_id);
    let dn = jstr(&mut env, &display_name);
    let au = jstr(&mut env, &avatar_url);
    with_client(&mut env, handle, |c| {
        c.set_room_member_profile(&rid, &uid, &dn, &au)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeForgetRoom(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.forget_room(&rid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativePeekRoomState(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.peek_room_state(&rid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativePeekRoomMessages(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    from_token: JString,
    to_token: JString,
    dir: JString,
    limit: jint,
    filter_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let ft = jstr(&mut env, &from_token);
    let tt = jstr(&mut env, &to_token);
    let d = jstr(&mut env, &dir);
    let fj = jstr(&mut env, &filter_json);
    with_client(&mut env, handle, |c| {
        c.peek_room_messages(&rid, &ft, &tt, &d, limit, &fj)
    })
}

// ---- Wave 1 Element Matrix Parity: Messaging & Discovery ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetRelations(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_id: JString,
    rel_type: JString,
    from_token: JString,
    limit: jint,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let eid = jstr(&mut env, &event_id);
    let rt = jstr(&mut env, &rel_type);
    let ft = jstr(&mut env, &from_token);
    with_client(&mut env, handle, |c| {
        c.get_relations(&rid, &eid, &rt, &ft, limit)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetRoomEvent(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let eid = jstr(&mut env, &event_id);
    with_client(&mut env, handle, |c| c.get_room_event(&rid, &eid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetEventContext(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_id: JString,
    limit: jint,
    filter_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let eid = jstr(&mut env, &event_id);
    let fj = jstr(&mut env, &filter_json);
    with_client(&mut env, handle, |c| {
        c.get_event_context(&rid, &eid, limit, &fj)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeTimestampToEvent(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    ts_ms: jlong,
    dir: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let d = jstr(&mut env, &dir);
    with_client(&mut env, handle, |c| c.timestamp_to_event(&rid, ts_ms, &d))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSearchRoomEvents(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    search_term: JString,
    keys_json: JString,
    filter_json: JString,
    order_by: JString,
    next_batch: JString,
) -> jstring {
    let st = jstr(&mut env, &search_term);
    let kj = jstr(&mut env, &keys_json);
    let fj = jstr(&mut env, &filter_json);
    let ob = jstr(&mut env, &order_by);
    let nb = jstr(&mut env, &next_batch);
    with_client(&mut env, handle, |c| {
        c.search_room_events(&st, &kj, &fj, &ob, &nb)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeReportEvent(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_id: JString,
    score: jint,
    reason: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let eid = jstr(&mut env, &event_id);
    let r = jstr(&mut env, &reason);
    with_client(&mut env, handle, |c| c.report_event(&rid, &eid, score, &r))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendSticker(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    body: JString,
    mxc_url: JString,
    encrypted_file_json: JString,
    info_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let b = jstr(&mut env, &body);
    let url = jstr(&mut env, &mxc_url);
    let efj = jstr(&mut env, &encrypted_file_json);
    let ij = jstr(&mut env, &info_json);
    with_client(&mut env, handle, |c| {
        c.send_sticker(&rid, &b, &url, &efj, &ij)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendLocation(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    body: JString,
    lat: jdouble,
    lon: jdouble,
    uncertainty: jdouble,
    description: JString,
    ts_ms: jlong,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let b = jstr(&mut env, &body);
    let desc = jstr(&mut env, &description);
    with_client(&mut env, handle, |c| {
        c.send_location(&rid, &b, lat, lon, uncertainty, &desc, ts_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativePreviewUrl(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    url: JString,
    ts_ms: jlong,
) -> jstring {
    let u = jstr(&mut env, &url);
    with_client(&mut env, handle, |c| c.preview_url(&u, ts_ms))
}

// ---- Wave 1 Element Matrix Parity: Account Data, Push, Emotes, Widgets ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativePutRoomTag(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    tag: JString,
    order: jdouble,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let t = jstr(&mut env, &tag);
    with_client(&mut env, handle, |c| c.put_room_tag(&rid, &t, order))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDeleteRoomTag(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    tag: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let t = jstr(&mut env, &tag);
    with_client(&mut env, handle, |c| c.delete_room_tag(&rid, &t))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetMarkedUnread(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    unread: jboolean,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.set_marked_unread(&rid, unread != 0))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetPushRules(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.get_push_rules())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetRoomNotificationLevel(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    level: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let lvl = jstr(&mut env, &level);
    with_client(&mut env, handle, |c| {
        c.set_room_notification_level(&rid, &lvl)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetKeywordPushRule(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    keyword: JString,
    notify: jboolean,
    highlight: jboolean,
) -> jstring {
    let kw = jstr(&mut env, &keyword);
    with_client(&mut env, handle, |c| {
        c.set_keyword_push_rule(&kw, notify != 0, highlight != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDeleteKeywordPushRule(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    keyword: JString,
) -> jstring {
    let kw = jstr(&mut env, &keyword);
    with_client(&mut env, handle, |c| c.delete_keyword_push_rule(&kw))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetUserEmotes(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.get_user_emotes())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetRoomEmotes(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    state_key: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let sk = jstr(&mut env, &state_key);
    with_client(&mut env, handle, |c| c.get_room_emotes(&rid, &sk))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSetRoomWidget(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    widget_json: JString,
    legacy_type: jboolean,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let wj = jstr(&mut env, &widget_json);
    with_client(&mut env, handle, |c| {
        c.set_room_widget(&rid, &wj, legacy_type != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRemoveRoomWidget(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    widget_id: JString,
    legacy_type: jboolean,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let wid = jstr(&mut env, &widget_id);
    with_client(&mut env, handle, |c| {
        c.remove_room_widget(&rid, &wid, legacy_type != 0)
    })
}

// ---- Wave 1 Element Matrix Parity: Auth & E2EE ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeList3pids(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
) -> jstring {
    with_client(&mut env, handle, |c| c.list_3pids())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRequestEmailToken(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    client_secret: JString,
    email: JString,
    send_attempt: jint,
    next_link: JString,
) -> jstring {
    let cs = jstr(&mut env, &client_secret);
    let em = jstr(&mut env, &email);
    let nl = jstr(&mut env, &next_link);
    with_client(&mut env, handle, |c| {
        c.request_email_token(&cs, &em, send_attempt, &nl)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeAdd3pid(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    client_secret: JString,
    sid: JString,
    auth_json: JString,
) -> jstring {
    let cs = jstr(&mut env, &client_secret);
    let s = jstr(&mut env, &sid);
    let aj = jstr(&mut env, &auth_json);
    with_client(&mut env, handle, |c| c.add_3pid(&cs, &s, &aj))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDelete3pid(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    medium: JString,
    address: JString,
) -> jstring {
    let m = jstr(&mut env, &medium);
    let a = jstr(&mut env, &address);
    with_client(&mut env, handle, |c| c.delete_3pid(&m, &a))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeDeactivateAccount(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    erase: jboolean,
    auth_json: JString,
) -> jstring {
    let aj = jstr(&mut env, &auth_json);
    with_client(&mut env, handle, |c| {
        c.deactivate_account(erase != 0, &aj)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRefreshAccessToken(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    refresh_token: JString,
) -> jstring {
    let rt = jstr(&mut env, &refresh_token);
    with_client(&mut env, handle, |c| c.refresh_access_token(&rt))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeUploadRoomKeysToBackup(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    version: JString,
    public_key_b64: JString,
    batch_size: jint,
) -> jstring {
    let v = jstr(&mut env, &version);
    let pk = jstr(&mut env, &public_key_b64);
    with_client(&mut env, handle, |c| {
        c.upload_room_keys_to_backup(&v, &pk, batch_size)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeRequestMissingSecrets(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    secret_names_json: JString,
    target_user_id: JString,
    target_device_id: JString,
) -> jstring {
    let sn = jstr(&mut env, &secret_names_json);
    let tuid = jstr(&mut env, &target_user_id);
    let tdid = jstr(&mut env, &target_device_id);
    with_client(&mut env, handle, |c| {
        c.request_missing_secrets(&sn, &tuid, &tdid)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeEvaluateUserTrust(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    user_id: JString,
    current_master_key: JString,
    pinned_master_key: JString,
    master_key_json: JString,
    our_usk_pub: JString,
) -> jstring {
    let uid = jstr(&mut env, &user_id);
    let cmk = jstr(&mut env, &current_master_key);
    let pmk = jstr(&mut env, &pinned_master_key);
    let mkj = jstr(&mut env, &master_key_json);
    let usk = jstr(&mut env, &our_usk_pub);
    with_client(&mut env, handle, |c| {
        c.evaluate_user_trust(&uid, &cmk, &pmk, &mkj, &usk)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendTimelineEvent(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_type: JString,
    content_json: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let et = jstr(&mut env, &event_type);
    let cj = jstr(&mut env, &content_json);
    with_client(&mut env, handle, |c| c.send_timeline_event(&rid, &et, &cj))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendMediaMessage(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    file_path: JString,
    mime_type: JString,
    filename: JString,
    caption: JString,
    encrypt: jboolean,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let fp = jstr(&mut env, &file_path);
    let mt = jstr(&mut env, &mime_type);
    let fnm = jstr(&mut env, &filename);
    let cap = jstr(&mut env, &caption);
    with_client(&mut env, handle, |c| {
        c.send_media_message(&rid, &fp, &mt, &fnm, &cap, encrypt != 0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeSendReadReceiptWithType(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    event_id: JString,
    receipt_type: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let eid = jstr(&mut env, &event_id);
    let rt = jstr(&mut env, &receipt_type);
    with_client(&mut env, handle, |c| {
        c.send_read_receipt_with_type(&rid, &eid, &rt)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeGetRoomMembers(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    with_client(&mut env, handle, |c| c.get_room_members(&rid))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ward_android_matrix_MatrixBridge_nativeModerateMember(
    mut env: JNIEnv,
    _cls: JClass,
    handle: jlong,
    room_id: JString,
    user_id: JString,
    action: JString,
    reason: JString,
) -> jstring {
    let rid = jstr(&mut env, &room_id);
    let uid = jstr(&mut env, &user_id);
    let act = jstr(&mut env, &action);
    let rsn = jstr(&mut env, &reason);
    with_client(&mut env, handle, |c| {
        c.moderate_member(&rid, &uid, &act, &rsn)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlite_store::SqliteCryptoStore;
    use ward_matrix::crypto::{
        CryptoStore, StoredBackupInfo, StoredCrossSigning, StoredDevice, StoredInboundMegolm,
        StoredOlmSession, StoredOutboundMegolm, StoredRoomEncryption, TrustLevel,
    };

    #[test]
    fn sqlite_crypto_store_roundtrip() {
        let store = SqliteCryptoStore::open(None).expect("open in-memory sqlite");
        let pk1 = store.get_or_create_pickle_key().unwrap();
        let pk2 = store.get_or_create_pickle_key().unwrap();
        assert_eq!(pk1, pk2);

        store.save_olm_account("acct-pickle-1").unwrap();
        assert_eq!(store.load_olm_account().unwrap().as_deref(), Some("acct-pickle-1"));

        store
            .save_olm_session(&StoredOlmSession {
                sender_key: "curveA".into(),
                session_id: "sess1".into(),
                pickle: "p1".into(),
                created_at: 100,
                last_used: 200,
            })
            .unwrap();
        assert_eq!(store.get_olm_sessions("curveA").unwrap().len(), 1);

        store
            .save_inbound_megolm(&StoredInboundMegolm {
                room_id: "!r:ex".into(),
                sender_key: "curveA".into(),
                session_id: "meg1".into(),
                pickle: "mp1".into(),
                forwarding_chain: vec!["k1".into()],
                backed_up: false,
            })
            .unwrap();
        assert_eq!(store.list_unbacked_up_megolm().unwrap().len(), 1);
        store.mark_megolm_backed_up("!r:ex", "curveA", "meg1").unwrap();
        assert_eq!(store.list_unbacked_up_megolm().unwrap().len(), 0);
        assert!(store.get_inbound_megolm("!r:ex", "curveA", "meg1").unwrap().unwrap().backed_up);

        store
            .save_outbound_megolm(&StoredOutboundMegolm {
                room_id: "!r:ex".into(),
                session_id: "out1".into(),
                pickle: "op1".into(),
                created_at: 10,
                message_count: 5,
                shared_devices: Default::default(),
            })
            .unwrap();
        assert!(store.get_outbound_megolm("!r:ex").unwrap().is_some());
        store.delete_outbound_megolm("!r:ex").unwrap();
        assert!(store.get_outbound_megolm("!r:ex").unwrap().is_none());

        store
            .save_device(&StoredDevice {
                user_id: "@a:ex".into(),
                device_id: "DEV1".into(),
                display_name: "Phone".into(),
                curve25519_key: "ck".into(),
                ed25519_key: "ek".into(),
                trust: TrustLevel::Verified,
                algorithms: vec!["m.megolm.v1.aes-sha2".into()],
                signatures_json: "{}".into(),
                deleted: false,
            })
            .unwrap();
        assert_eq!(store.list_user_devices("@a:ex").unwrap().len(), 1);
        store.mark_user_devices_deleted("@a:ex").unwrap();
        assert_eq!(store.list_user_devices("@a:ex").unwrap().len(), 0);

        store
            .set_room_encryption(
                "!r:ex",
                &StoredRoomEncryption {
                    encrypted: true,
                    algorithm: "m.megolm.v1.aes-sha2".into(),
                    rotation_ms: 1000,
                    rotation_msgs: 50,
                },
            )
            .unwrap();
        assert!(store.get_room_encryption("!r:ex").unwrap().encrypted);

        store
            .save_cross_signing(&StoredCrossSigning {
                master_public: Some("msk".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            store.load_cross_signing().unwrap().master_public.as_deref(),
            Some("msk")
        );

        store
            .save_backup_info(&StoredBackupInfo {
                version: "1".into(),
                decryption_key_b64: "dk".into(),
                ssss_default_key_id: "kid".into(),
            })
            .unwrap();
        assert_eq!(store.load_backup_info().unwrap().version, "1");
    }

    #[test]
    fn client_lifecycle_and_diagnostics() {
        let cfg = serde_json::json!({
            "homeserver_url": "https://matrix.example.org",
            "user_id": "@alice:example.org",
            "device_id": "ANDROID1",
            "access_token": "tok123",
            "data_dir": ""
        })
        .to_string();
        let h = client::create_client(&cfg);
        assert!(h > 0);
        let c = client::get_client(h).expect("client present");
        let diag = c.encryption_diagnostics();
        assert!(diag.contains("@alice:example.org"));
        assert!(diag.contains("ANDROID1"));
        assert!(diag.contains("Olm Account: present"));
        client::destroy_client(h);
        assert!(client::get_client(h).is_none());
    }

    #[test]
    fn admin_and_account_json_validation() {
        let cfg = serde_json::json!({
            "homeserver_url": "https://matrix.example.org",
            "user_id": "@alice:example.org",
            "device_id": "ANDROID1",
            "access_token": "tok123",
            "data_dir": ""
        })
        .to_string();
        let h = client::create_client(&cfg);
        let c = client::get_client(h).expect("client present");
        assert!(c.delete_devices("not-json", "").contains("\"error\""));
        assert!(c.set_ignored_users("not-json").contains("\"error\""));
        assert!(c.add_space_child("!s:ex", "!r:ex", "not-json", false).contains("\"error\""));
        assert!(c.admin_upsert_user("@bob:ex", "not-json").contains("\"error\""));
        assert!(c.admin_delete_room("!r:ex", "not-json").contains("\"error\""));
        assert!(c.admin_create_registration_token("not-json").contains("\"error\""));
        client::destroy_client(h);
    }

    #[test]
    fn resolved_name_derives_dm_and_group_names() {
        let mut meta = client::RoomMeta::default();
        meta.members.insert("@alice:matrix.org".into());
        meta.members.insert("@thev0id:matrix.org".into());
        assert_eq!(meta.resolved_name("!NzC:matrix.org", "@alice:matrix.org"), "thev0id");

        meta.member_names.insert("@thev0id:matrix.org".into(), "The Void".into());
        assert_eq!(meta.resolved_name("!NzC:matrix.org", "@alice:matrix.org"), "The Void");

        meta.canonical_alias = "#void:matrix.org".into();
        assert_eq!(meta.resolved_name("!NzC:matrix.org", "@alice:matrix.org"), "#void:matrix.org");

        meta.name = "General".into();
        assert_eq!(meta.resolved_name("!NzC:matrix.org", "@alice:matrix.org"), "General");
    }

    #[test]
    fn effective_is_direct_and_peer_detection() {
        let mut meta = client::RoomMeta::default();
        meta.members.insert("@alice:matrix.org".into());
        meta.members.insert("@thev0id:matrix.org".into());
        meta.member_avatars
            .insert("@thev0id:matrix.org".into(), "mxc://matrix.org/av1".into());
        assert!(meta.effective_is_direct("@alice:matrix.org"));
        let peers_map = std::collections::HashMap::new();
        let peer = meta.direct_peer("!NzC:matrix.org", "@alice:matrix.org", &peers_map);
        assert_eq!(peer, "@thev0id:matrix.org");
        assert_eq!(
            meta.resolved_avatar("@alice:matrix.org", &peer),
            "mxc://matrix.org/av1"
        );

        // Public or named room without explicit is_direct is NOT treated as a 1:1 DM
        meta.name = "Fedora".into();
        assert!(!meta.effective_is_direct("@alice:matrix.org"));

        // Explicit m.direct / m.room.member is_direct overrides name
        meta.is_direct = true;
        assert!(meta.effective_is_direct("@alice:matrix.org"));

        // Spaces are never direct DMs
        meta.room_type = "m.space".into();
        assert!(!meta.effective_is_direct("@alice:matrix.org"));
    }

    #[test]
    fn send_methods_reject_invalid_event_ids() {
        let cfg = serde_json::json!({
            "homeserver_url": "https://matrix.example.org",
            "user_id": "@alice:example.org",
            "device_id": "DEV1",
            "access_token": "tok",
            "data_dir": ""
        })
        .to_string();
        let h = client::create_client(&cfg);
        assert!(h > 0);
        let c = client::get_client(h).expect("create client");

        // Swapped body/event_id must be rejected cleanly before network send
        let r1 = c.send_message(
            "!r:example.org",
            "$ev123",
            "",
            "not an event id body text",
            "",
            "m.text",
        );
        assert!(r1.contains("\"error\""), "expected invalid event_id error: {r1}");

        let r2 = c.send_edit("!r:example.org", "bad-id", "fixed", "");
        assert!(r2.contains("\"error\""), "expected invalid event_id error: {r2}");

        let r3 = c.send_reaction("!r:example.org", "bad-id", "👍");
        assert!(r3.contains("\"error\""), "expected invalid event_id error: {r3}");

        let r4 = c.send_thread_reply("!r:example.org", "bad-root", "hello", "", "");
        assert!(r4.contains("\"error\""), "expected invalid event_id error: {r4}");

        let r5 = c.send_poll_response("!r:example.org", "bad-poll", r#"["a1"]"#);
        assert!(r5.contains("\"error\""), "expected invalid event_id error: {r5}");

        client::destroy_client(h);
    }

    #[test]
    fn sqlite_crypto_store_enforces_permanent_fail_closed_encryption() {
        let store = SqliteCryptoStore::open(None).expect("open in-memory sqlite");
        store
            .set_room_encryption(
                "!enc:example.org",
                &StoredRoomEncryption {
                    encrypted: true,
                    algorithm: "m.megolm.v1.aes-sha2".into(),
                    rotation_ms: 604_800_000,
                    rotation_msgs: 100,
                },
            )
            .unwrap();
        let downgrade = store.set_room_encryption(
            "!enc:example.org",
            &StoredRoomEncryption {
                encrypted: false,
                algorithm: String::new(),
                rotation_ms: 0,
                rotation_msgs: 0,
            },
        );
        assert!(
            matches!(
                downgrade,
                Err(ward_matrix::MatrixError::EncryptedRoomFailClosed(_))
            ),
            "expected EncryptedRoomFailClosed on downgrade, got: {downgrade:?}"
        );
        assert!(store.get_room_encryption("!enc:example.org").unwrap().encrypted);
    }

    #[test]
    fn sqlite_backup_export_and_import_roundtrips_real_megolm_session() {
        use std::sync::Arc;
        use ward_matrix::crypto::backup::BackupManager;
        use ward_matrix::crypto::MatrixCryptoMachine;
        use ward_matrix::types::MatrixEvent;

        let store_a = Arc::new(SqliteCryptoStore::open(None).expect("open sqlite A"));
        let pk_a = store_a.get_or_create_pickle_key().unwrap();
        let machine_a = MatrixCryptoMachine::load_or_create(
            "@alice:example.org",
            "ANDROID1",
            pk_a,
            Arc::clone(&store_a) as Arc<dyn CryptoStore>,
        )
        .unwrap();

        let room_id = "!enc:example.org";
        let ct = machine_a
            .megolm
            .encrypt_room_event(
                &machine_a.olm,
                room_id,
                "m.room.message",
                &serde_json::json!({"msgtype": "m.text", "body": "sqlite-megolm-ok"}),
            )
            .unwrap();

        let sessions = store_a.list_all_inbound_megolm().unwrap();
        let exported = machine_a.backup.export_stored_sessions(&sessions).unwrap();
        assert_eq!(exported.len(), 1);
        let armored =
            BackupManager::export_encrypted_key_file(&exported, "passphrase123", 1000).unwrap();

        let store_b = Arc::new(SqliteCryptoStore::open(None).expect("open sqlite B"));
        let pk_b = store_b.get_or_create_pickle_key().unwrap();
        let machine_b = MatrixCryptoMachine::load_or_create(
            "@alice:example.org",
            "ANDROID2",
            pk_b,
            Arc::clone(&store_b) as Arc<dyn CryptoStore>,
        )
        .unwrap();
        let imported = machine_b
            .backup
            .import_encrypted_key_file(&machine_b.megolm, &armored, "passphrase123")
            .unwrap();
        assert_eq!(imported, 1);

        let ev = MatrixEvent {
            event_type: "m.room.encrypted".into(),
            content: ct,
            event_id: Some("$ev1".into()),
            sender: Some("@alice:example.org".into()),
            origin_server_ts: Some(1_700_000_000_000),
            state_key: None,
            room_id: Some(room_id.into()),
            unsigned: None,
            redacts: None,
        };
        let dec = machine_b.decrypt_room_event(room_id, &ev).unwrap();
        assert_eq!(dec.content["body"], "sqlite-megolm-ok");
    }
}
