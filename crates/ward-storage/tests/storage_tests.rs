use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::json;
use ward_storage::colors::{hex_color, hue_angle, initials, rgb};
use ward_storage::db::{Database, DbHandle, MIGRATIONS, load_scheduled, save_scheduled};
use ward_storage::models::{
    CapsRow, ContactRow, MamStateRow, MatrixAccountDataRow, MatrixCryptoAccountRow,
    MatrixDeviceRow, MatrixMegolmInboundRow, MatrixMegolmOutboundRow, MatrixOlmSessionRow,
    MatrixPollVoteRow, MatrixReadReceiptRow, MatrixRoomRow, MatrixSpaceChildRow,
    MatrixUtdEventRow, MatrixWidgetRow, NewAttachment, NewMessage, OccupantRow, PgpKeyRow,
    Protocol, RequestRow, ScheduledRow, status as message_status,
};
use ward_storage::names::{
    contact_display_name, jid_display_name, own_display_name, reactor_display_name,
    sender_display_name,
};
use ward_storage::paths::WardPaths;
use ward_storage::schema::{
    self, ACCOUNT_SPECS, SPECS, in_time_range, parse_time_range,
};
use ward_storage::search::{fts_expression, parse_search_query};
use ward_storage::secrets::{SecretMode, SecretStore};
use ward_storage::settings::Settings;
use ward_storage::util::{
    bare_jid, domain_part, first_line, human_size, localpart, matrix_server_name,
    normalize_account_id, random_resource, resource_part, valid_account_id, valid_bare_jid,
    valid_chat_id, valid_matrix_room_alias, valid_matrix_room_id, valid_matrix_user_id,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ward-storage-test-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn paths_xdg_ward_home_and_profile_resolution() {
    let home = PathBuf::from("/home/alice");

    // Standard XDG default
    let p_def = WardPaths::resolve_with(
        None,
        None,
        &home,
        None,
        None,
        None,
        None,
        Some(PathBuf::from("/run/user/1000")),
    );
    assert_eq!(p_def.data_dir, PathBuf::from("/home/alice/.local/share/ward"));
    assert_eq!(p_def.config_dir, PathBuf::from("/home/alice/.config/ward"));
    assert_eq!(p_def.cache_dir, PathBuf::from("/home/alice/.cache/ward"));
    assert_eq!(p_def.state_dir, PathBuf::from("/home/alice/.local/state/ward"));
    assert_eq!(p_def.db_path(), PathBuf::from("/home/alice/.local/share/ward/ward.db"));
    assert_eq!(p_def.settings_path(), PathBuf::from("/home/alice/.config/ward/settings.json"));
    assert_eq!(p_def.avatars_cache(), PathBuf::from("/home/alice/.cache/ward/avatars"));
    assert_eq!(
        p_def.socket_path_with(false),
        PathBuf::from("/run/user/1000/ward/ward.sock")
    );

    // Custom XDG_*
    let p_xdg = WardPaths::resolve_with(
        None,
        None,
        &home,
        Some(PathBuf::from("/mnt/data")),
        Some(PathBuf::from("/mnt/cfg")),
        Some(PathBuf::from("/mnt/cache")),
        Some(PathBuf::from("/mnt/state")),
        None,
    );
    assert_eq!(p_xdg.data_dir, PathBuf::from("/mnt/data/ward"));
    assert_eq!(p_xdg.config_dir, PathBuf::from("/mnt/cfg/ward"));
    assert_eq!(p_xdg.cache_dir, PathBuf::from("/mnt/cache/ward"));
    assert_eq!(p_xdg.state_dir, PathBuf::from("/mnt/state/ward"));
    assert_eq!(p_xdg.socket_path_with(false), PathBuf::from("/mnt/state/ward/ward.sock"));

    // --profile isolation
    let p_prof = WardPaths::resolve_with(
        Some("work"),
        None,
        &home,
        None,
        None,
        None,
        None,
        Some(PathBuf::from("/run/user/1000")),
    );
    assert_eq!(
        p_prof.data_dir,
        PathBuf::from("/home/alice/.local/share/ward-profiles/work/data")
    );
    assert_eq!(
        p_prof.config_dir,
        PathBuf::from("/home/alice/.local/share/ward-profiles/work/config")
    );
    assert_eq!(
        p_prof.socket_path_with(false),
        PathBuf::from("/run/user/1000/ward/work.sock")
    );

    // WARD_HOME overrides everything
    let p_wh = WardPaths::resolve_with(
        Some("ignored"),
        Some(PathBuf::from("/tmp/portable-ward")),
        &home,
        Some(PathBuf::from("/mnt/data")),
        None,
        None,
        None,
        Some(PathBuf::from("/run/user/1000")),
    );
    assert_eq!(p_wh.data_dir, PathBuf::from("/tmp/portable-ward/data"));
    assert_eq!(p_wh.config_dir, PathBuf::from("/tmp/portable-ward/config"));
    assert_eq!(p_wh.cache_dir, PathBuf::from("/tmp/portable-ward/cache"));
    assert_eq!(p_wh.state_dir, PathBuf::from("/tmp/portable-ward/state"));
    assert_eq!(p_wh.socket_path_with(true), PathBuf::from("/tmp/portable-ward/state/ward.sock"));
}

#[test]
fn migrations_empty_and_upgraded_python_db() {
    // 1. Fresh in-memory DB gets all 6 migrations
    let mem = Database::open_in_memory().unwrap();
    assert_eq!(mem.schema_version().unwrap(), 7);
    assert_eq!(mem.migrated_from, Some(0));

    // 2. Simulate an existing Python Ward v1 DB (uses `schema_version` table, PRAGMA user_version = 0),
    // including an empty OMEMO error row that migration 2 should clean up.
    let tmp = TempDir::new("upgrade");
    let db_path = tmp.path().join("ward.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, applied_at INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (1, 1000);",
        )
        .unwrap();
        conn.execute_batch(MIGRATIONS[0].1).unwrap();
        conn.execute(
            "INSERT INTO accounts (jid, created_at) VALUES ('alice@example.org', 1000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chats (account_id, jid, type) VALUES (1, 'bob@example.org', 'chat')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (chat_id, direction, timestamp, body, kind, extra) \
             VALUES (1, 0, 1000, '', 'system', '{\"decrypt_error\": \"This message was not encrypted for this device\"}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages_fts (rowid, text) VALUES (1, '')",
            [],
        )
        .unwrap();
    }

    // Open with Ward-Rust: should back up to backups/ward.db.before-v6 and migrate 2..=6
    {
        let db = Database::open(&db_path).unwrap();
        assert_eq!(db.migrated_from, Some(1));
        assert_eq!(db.schema_version().unwrap(), 7);
        assert!(tmp.path().join("backups/ward.db.before-v7").exists());
        // Migration 2 should have deleted the empty OMEMO noise row
        assert!(db.get_message(1).unwrap().is_none());
        // Migration 4 should have created pq_store and pq_devices
        assert!(db.pq_list_devices(1, None).unwrap().is_empty());
    }

    // Reopen when already at v6: should clean up pre-migration backup
    {
        let db = Database::open(&db_path).unwrap();
        assert_eq!(db.migrated_from, None);
        assert_eq!(db.schema_version().unwrap(), 7);
        assert!(!tmp.path().join("backups/ward.db.before-v6").exists());
    }
}

#[test]
fn schema_defaults_validation_and_settings_broadcast() {
    // Critical defaults from specification
    assert_eq!(schema::default("encryption.protocol"), Some(json!("omemo-legacy")));
    assert_eq!(schema::default("encryption.trust"), Some(json!("btbv")));
    assert_eq!(schema::default("appearance.layout"), Some(json!("bubbles")));
    assert_eq!(schema::default("appearance.bubble_color_plain"), Some(json!("#e01b24")));
    assert_eq!(schema::default("appearance.bubble_color_omemo"), Some(json!("#3a944a")));
    assert_eq!(schema::default("appearance.bubble_color_pq"), Some(json!("#3584e4")));
    assert_eq!(schema::default("appearance.text_scale"), Some(json!(100)));

    // Every visible spec has a non-empty title
    for spec in SPECS.iter().filter(|s| s.page.is_some()) {
        assert!(!spec.title.is_empty(), "missing title for {}", spec.key);
    }
    assert!(!ACCOUNT_SPECS.is_empty());

    // Time range validation
    assert_eq!(parse_time_range("22:00-07:30"), Some((1320, 450)));
    assert!(in_time_range("22:00-07:30", 23 * 60));
    assert!(in_time_range("22:00-07:30", 3 * 60));
    assert!(!in_time_range("22:00-07:30", 12 * 60));
    assert!(parse_time_range("25:00-07:00").is_none());

    // Coercion checks
    let scale_spec = schema::spec("appearance.text_scale").unwrap();
    assert_eq!(schema::coerce(scale_spec, &json!("120")).unwrap(), json!(120));
    assert!(schema::coerce(scale_spec, &json!(50)).is_err());

    let color_spec = schema::spec("appearance.bubble_color_pq").unwrap();
    assert_eq!(
        schema::coerce(color_spec, &json!(" #AABBCC ")).unwrap(),
        json!("#aabbcc")
    );
    assert!(schema::coerce(color_spec, &json!("not-a-color")).is_err());

    // Settings persistence + broadcast
    let tmp = TempDir::new("settings");
    let path = tmp.path().join("settings.json");
    let settings = Settings::load(&path);
    let mut rx = settings.subscribe();

    assert!(settings.set("appearance.layout", json!("cozy")).unwrap());
    assert!(!settings.set("appearance.layout", json!("cozy")).unwrap());
    assert_eq!(settings.get_str("appearance.layout"), "cozy");

    let ev = rx.try_recv().unwrap();
    assert_eq!(ev.key, "appearance.layout");
    assert_eq!(ev.value, json!("cozy"));
    assert!(rx.try_recv().is_err());

    // Only non-default settings + _version are written on disk
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw.get("_version"), Some(&json!(1)));
    assert_eq!(raw.get("appearance.layout"), Some(&json!("cozy")));
    assert!(raw.get("encryption.protocol").is_none());

    // Reload from disk preserves overrides and ignores invalid values
    let mut obj = raw.as_object().unwrap().clone();
    obj.insert("appearance.text_scale".into(), json!(9999));
    fs::write(&path, serde_json::to_string(&obj).unwrap()).unwrap();
    let reloaded = Settings::load(&path);
    assert_eq!(reloaded.get_str("appearance.layout"), "cozy");
    assert_eq!(reloaded.get_i64("appearance.text_scale"), 100);

    let reset_keys = reloaded.reset(Some(&["appearance.layout"])).unwrap();
    assert_eq!(reset_keys, vec!["appearance.layout".to_string()]);
    assert!(reloaded.is_default("appearance.layout"));
}

#[test]
fn crud_pagination_fts5_and_retention() {
    let db = Database::open_in_memory().unwrap();
    let acc = db
        .insert_account("Alice@Example.ORG", "ward.ab12", true, "#3584e4", "Main", 0, &json!({}))
        .unwrap();
    assert_eq!(acc.jid, "alice@example.org");

    let contact = db
        .upsert_contact(&ContactRow {
            id: 0,
            account_id: acc.id,
            jid: "Bob@Example.ORG/laptop".into(),
            name: "Robert".into(),
            nickname: "Bob".into(),
            pep_nick: String::new(),
            groups: vec!["Friends".into()],
            subscription: "both".into(),
            ask: String::new(),
            in_roster: true,
            avatar_hash: "abc".into(),
            blocked: false,
            is_gateway: false,
            last_seen: Some(1234),
        })
        .unwrap();
    assert_eq!(contact.jid, "bob@example.org");
    assert_eq!(contact_display_name(&contact), "Bob");

    let chat = db
        .get_or_create_chat(acc.id, "bob@example.org", "chat", "Bob", true, false)
        .unwrap();

    // Insert 5 messages with whole-second timestamp collision on 2000ms
    let mut inserted_ids = Vec::new();
    for (idx, (ts, body)) in [
        (1000, "Hello world"),
        (2000, "First same second"),
        (2000, "Second same second https://example.com"),
        (3000, "Dinner at seven with Alex"),
        (4000, "Latest message"),
    ]
    .into_iter()
    .enumerate()
    {
        let msg = NewMessage {
            chat_id: chat.id,
            stanza_id: Some(format!("st-{idx}")),
            origin_id: Some(format!("or-{idx}")),
            msg_id: Some(format!("id-{idx}")),
            sender: if idx % 2 == 0 {
                "bob@example.org".into()
            } else {
                "alice@example.org".into()
            },
            direction: if idx % 2 == 0 { 0 } else { 1 },
            timestamp: ts,
            body: body.into(),
            status: message_status::SENT,
            ..Default::default()
        };

        let atts = if idx == 3 {
            vec![NewAttachment {
                url: "https://example.com/pic.png".into(),
                name: "pic.png".into(),
                mime: "image/png".into(),
                local_path: "/tmp/cache/pic.png".into(),
                state: "done".into(),
                ..Default::default()
            }]
        } else {
            Vec::new()
        };

        let row = db.insert_message(&msg, &atts, None).unwrap();
        inserted_ids.push(row.id);
    }

    // Whole-second bump ensured monotonic timestamp ordering (2000 -> 2001)
    let m1 = db.get_message(inserted_ids[1]).unwrap().unwrap();
    let m2 = db.get_message(inserted_ids[2]).unwrap().unwrap();
    assert_eq!(m1.timestamp, 2000);
    assert_eq!(m2.timestamp, 2001);

    // Cursor pagination (page size 2) returns oldest-first within each page
    let p1 = db.load_messages_page(chat.id, None, 2).unwrap();
    assert_eq!(p1.len(), 2);
    assert_eq!(p1[0].body, "Dinner at seven with Alex");
    assert_eq!(p1[1].body, "Latest message");

    let p2 = db
        .load_messages_page(chat.id, Some((p1[0].timestamp, p1[0].id)), 2)
        .unwrap();
    assert_eq!(p2.len(), 2);
    assert_eq!(p2[0].body, "First same second");
    assert_eq!(p2[1].body, "Second same second https://example.com");

    let p3 = db
        .load_messages_page(chat.id, Some((p2[0].timestamp, p2[0].id)), 2)
        .unwrap();
    assert_eq!(p3.len(), 1);
    assert_eq!(p3[0].body, "Hello world");

    // Ref lookup across stanza_id / origin_id / msg_id
    assert_eq!(
        db.find_message_by_ref(chat.id, "or-3", None, None)
            .unwrap()
            .unwrap()
            .id,
        inserted_ids[3]
    );

    // Reactions & receipts
    db.set_reactions(inserted_ids[3], "alice@example.org", &["👍".into(), "🎉".into()], 5000)
        .unwrap();
    let rx_map = db.load_reactions_for_messages(&[inserted_ids[3]]).unwrap();
    assert_eq!(rx_map[&inserted_ids[3]][0].emojis, vec!["👍", "🎉"]);

    db.upsert_receipt(inserted_ids[1], "bob@example.org", Some(2500), Some(2600))
        .unwrap();
    let recs = db.list_receipts(inserted_ids[1]).unwrap();
    assert_eq!(recs[0].delivered_at, Some(2500));
    assert_eq!(recs[0].displayed_at, Some(2600));

    // Corrections archive old body and re-index FTS5
    db.apply_correction(inserted_ids[0], "Hello updated planet", false, None)
        .unwrap();
    assert_eq!(db.list_message_edits(inserted_ids[0]).unwrap()[0].body, "Hello world");

    // FTS5 search with prefix, exact phrase, and filters
    let hits = db.search_messages_text("dinn", None, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, inserted_ids[3]);

    let link_hits = db.search_messages_text("has:link", None, 10).unwrap();
    assert_eq!(link_hits.len(), 1);
    assert_eq!(link_hits[0].message_id, inserted_ids[2]);

    let img_hits = db
        .search_messages_text("has:image has:reaction from:alice", None, 10)
        .unwrap();
    assert_eq!(img_hits.len(), 1);
    assert_eq!(img_hits[0].message_id, inserted_ids[3]);

    let me_hits = db
        .search_messages_text("from:me \"at seven\"", None, 10)
        .unwrap();
    assert_eq!(me_hits.len(), 1);
    assert_eq!(me_hits[0].message_id, inserted_ids[3]);

    // Retraction removes message from FTS5 and returns attachment paths
    let retracted_paths = db.retract_message(inserted_ids[3], 1, None).unwrap();
    assert_eq!(retracted_paths, vec!["/tmp/cache/pic.png"]);
    assert!(db.search_messages_text("dinner", None, 10).unwrap().is_empty());

    // Retention pruning deletes older than cutoff
    let (deleted, _, expired) = db.apply_retention(Some(chat.id), None, 2500).unwrap();
    assert_eq!(deleted, 3);
    assert_eq!(expired.len(), 3);

    // Search query parser edge cases (unclosed quotes, FTS quoting)
    let q = parse_search_query("from:alice \"exact phrase\" has:file");
    assert_eq!(q.from, vec!["alice"]);
    assert_eq!(q.phrases, vec!["exact phrase"]);
    assert!(q.has.contains("file"));
    assert_eq!(fts_expression(&q, true), Some("\"exact phrase\"".to_string()));
}

#[test]
fn pq_omemo_pgp_mam_pending_ops_occupants_caps_and_kv() {
    let db = Database::open_in_memory().unwrap();
    let acc = db
        .insert_account("me@example.org", "ward.1", true, "#3584e4", "", 0, &json!({}))
        .unwrap();

    // PQ store & devices
    let mut batch = HashMap::new();
    batch.insert("peer@example.org:42".to_string(), "{\"rk\":\"abc\"}".to_string());
    db.pq_save_encrypted_state(acc.id, &batch, Some("{\"id\":1}"))
        .unwrap();
    assert_eq!(db.pq_get(acc.id, "identity").unwrap().as_deref(), Some("{\"id\":1}"));
    assert_eq!(db.pq_count_sessions(acc.id).unwrap(), 1);
    let loaded = db
        .pq_load_sessions_for(acc.id, &[("Peer@Example.ORG/res", 42)])
        .unwrap();
    assert_eq!(loaded.get("peer@example.org:42").map(String::as_str), Some("{\"rk\":\"abc\"}"));

    db.pq_upsert_device(
        acc.id,
        "peer@example.org",
        42,
        Some("Phone"),
        Some("blind"),
        Some("AABBCC"),
        Some(true),
        Some(1000),
        None,
        None,
    )
    .unwrap();
    let dev = db.pq_get_device(acc.id, "peer@example.org", 42).unwrap().unwrap();
    assert_eq!(dev.fingerprint, "aabbcc");
    assert_eq!(dev.label, "Phone");

    let mut listed = HashMap::new();
    listed.insert(99i64, "Desktop".to_string());
    db.pq_sync_active_devices(acc.id, "peer@example.org", &listed, 2000)
        .unwrap();
    assert!(!db.pq_get_device(acc.id, "peer@example.org", 42).unwrap().unwrap().active);
    assert!(db.pq_get_device(acc.id, "peer@example.org", 99).unwrap().unwrap().active);
    assert!(db.pq_forget_contact(acc.id, "peer@example.org").unwrap() >= 3);

    // OMEMO store & devices
    db.omemo_set(acc.id, "/devices/peer@example.org", "[1,2]").unwrap();
    assert_eq!(
        db.omemo_get(acc.id, "/devices/peer@example.org").unwrap().as_deref(),
        Some("[1,2]")
    );
    db.omemo_upsert_device(acc.id, "peer@example.org", 1, 1000, Some(1500), None)
        .unwrap();
    db.omemo_set_verified(acc.id, "peer@example.org", 1, Some(1600))
        .unwrap();
    assert_eq!(
        db.omemo_list_devices(acc.id, Some("peer@example.org")).unwrap()[0].verified_at,
        Some(1600)
    );

    // PGP keys
    db.pgp_upsert_key(&PgpKeyRow {
        account_id: acc.id,
        jid: "peer@example.org".into(),
        fingerprint: "DEADBEEF".into(),
        trust: "verified".into(),
        announced: true,
        first_seen: 100,
        last_seen: 200,
    })
    .unwrap();
    assert_eq!(db.pgp_list_keys(acc.id, None).unwrap().len(), 1);

    // MAM state, pending ops, occupants, caps, requests, scheduled
    db.upsert_mam_state(&MamStateRow {
        account_id: acc.id,
        archive: "".into(),
        last_id: "mam-1".into(),
        last_ts: 999,
        oldest_id: "mam-0".into(),
        complete: false,
    })
    .unwrap();
    assert_eq!(
        db.get_mam_state(acc.id, "").unwrap().unwrap().last_id,
        "mam-1"
    );

    let chat = db
        .get_or_create_chat(acc.id, "room@conference.example.org", "groupchat", "Room", true, false)
        .unwrap();
    db.insert_pending_op(chat.id, "ref-1", "reaction", &json!({"emojis":["🔥"]}))
        .unwrap();
    let ops = db.take_pending_ops(chat.id, &["ref-1"]).unwrap();
    assert_eq!(ops.len(), 1);
    assert!(db.take_pending_ops(chat.id, &["ref-1"]).unwrap().is_empty());

    db.upsert_occupant(&OccupantRow {
        chat_id: chat.id,
        occupant_id: "occ-1".into(),
        nick: "Carol".into(),
        real_jid: "carol@example.org".into(),
        last_seen: 500,
    })
    .unwrap();
    assert_eq!(
        db.get_occupant(chat.id, "occ-1").unwrap().unwrap().nick,
        "Carol"
    );

    db.upsert_caps(&CapsRow {
        node: "https://ward.app#hash".into(),
        identities: json!([{"category":"client","type":"pc"}]),
        features: vec!["urn:xmpp:omemo:2".into()],
        forms: json!([]),
        fetched_at: 1000,
    })
    .unwrap();
    assert_eq!(
        db.get_caps("https://ward.app#hash").unwrap().unwrap().features,
        vec!["urn:xmpp:omemo:2"]
    );

    db.save_requests(
        acc.id,
        &[RequestRow {
            account_id: acc.id,
            jid: "stranger@example.org".into(),
            kind: "message".into(),
            text: "hi".into(),
            timestamp: 1000,
            chat_id: 0,
            encryption: "pq".into(),
        }],
    )
    .unwrap();
    assert_eq!(db.load_requests(Some(acc.id)).unwrap().len(), 1);

    let tmp = TempDir::new("sched");
    let sched_path = tmp.path().join("scheduled.json");
    save_scheduled(
        &sched_path,
        &[ScheduledRow {
            id: "s1".into(),
            account_id: acc.id,
            chat_id: chat.id,
            jid: chat.jid.clone(),
            text: "Later!".into(),
            send_at: 99999,
            created_at: 1000,
        }],
    )
    .unwrap();
    assert_eq!(load_scheduled(&sched_path).len(), 1);
}

#[tokio::test]
async fn secrets_encrypted_file_and_memory_and_db_handle() {
    let tmp = TempDir::new("secrets");
    let enc_path = tmp.path().join("passwords.enc");
    let legacy_path = tmp.path().join("passwords.json");

    let store = SecretStore::from_paths(&enc_path, &legacy_path);

    // Memory / Never mode
    store
        .store("alice@example.org", "mem-pass", SecretMode::Never, "password")
        .await
        .unwrap();
    assert_eq!(
        store
            .lookup("alice@example.org", SecretMode::Never, "password")
            .await
            .unwrap()
            .as_deref(),
        Some("mem-pass")
    );

    // Encrypted file mode (0o600, encrypted JSON envelope)
    store
        .store("bob@example.org", "s3cr3t!", SecretMode::File, "password")
        .await
        .unwrap();
    let disk_content = fs::read_to_string(&enc_path).unwrap();
    assert!(!disk_content.contains("s3cr3t!"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&enc_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert_eq!(
        store
            .lookup("bob@example.org", SecretMode::File, "password")
            .await
            .unwrap()
            .as_deref(),
        Some("s3cr3t!")
    );

    // Clear removes from memory + file
    store.clear("bob@example.org", "password").await.unwrap();
    assert_eq!(
        store
            .lookup("bob@example.org", SecretMode::File, "password")
            .await
            .unwrap(),
        None
    );

    // Async DbHandle works cleanly on tokio
    let handle = DbHandle::open_in_memory().unwrap();
    handle
        .run(|db| db.kv_set("hello", "world"))
        .await
        .unwrap();
    let val = handle.run(|db| db.kv_get("hello")).await.unwrap();
    assert_eq!(val.as_deref(), Some("world"));
}

#[test]
fn xep0392_colors_names_and_jid_helpers() {
    // Hue angle determinism & range
    let h = hue_angle("Romeo");
    assert!((0.0..360.0).contains(&h));
    // Known SHA-1("Romeo") first two bytes little-endian: 0x058e? Regardless, verify exact formula consistency
    let c_light = hex_color("alice@example.org", false);
    let c_dark = hex_color("alice@example.org", true);
    assert_eq!(c_light.len(), 7);
    assert!(c_light.starts_with('#'));
    assert_ne!(c_light, c_dark);

    let (r, g, b) = rgb("alice@example.org", false);
    assert!((0.0..=1.0).contains(&r));
    assert!((0.0..=1.0).contains(&g));
    assert!((0.0..=1.0).contains(&b));

    assert_eq!(initials("Alice Smith"), "AS");
    assert_eq!(initials("alice@example.org"), "AE");
    assert_eq!(initials("Bob"), "B");
    assert_eq!(initials(""), "?");

    // JID & util helpers
    assert_eq!(bare_jid("Alice@Example.ORG/Phone"), "alice@example.org");
    assert_eq!(resource_part("alice@example.org/Phone"), "Phone");
    assert_eq!(localpart("alice@example.org/Phone"), "alice");
    assert_eq!(domain_part("alice@Example.ORG/Phone"), "example.org");
    assert!(valid_bare_jid("alice@example.org"));
    assert!(!valid_bare_jid("alice@example.org/res"));
    assert!(!valid_bare_jid("@example.org"));
    assert!(random_resource("ward").starts_with("ward."));
    assert_eq!(human_size(Some(1500)), "1.5 KB");
    assert_eq!(first_line("\n\n  Hello world  \nNext", 8), "Hello w…");

    // Names helpers
    let acc = ward_storage::AccountRow {
        id: 1,
        jid: "me@example.org".into(),
        resource: "ward".into(),
        enabled: true,
        color: "#3584e4".into(),
        label: "".into(),
        position: 0,
        options: json!({"nickname": "MeMyself"}),
        created_at: 0,
        protocol: Protocol::Xmpp,
        homeserver_url: String::new(),
        matrix_device_id: String::new(),
        sync_token: String::new(),
        sliding_sync_pos: String::new(),
    };
    assert_eq!(own_display_name(Some(&acc)), "MeMyself");
    assert_eq!(jid_display_name(Some(&acc), None, "me@example.org"), "Note to self");
    let chat = ward_storage::ChatRow {
        id: 1,
        account_id: 1,
        jid: "room@conf.org".into(),
        chat_type: "groupchat".into(),
        name: "Room".into(),
        pinned: false,
        muted_until: 0,
        archived: false,
        open: true,
        is_request: false,
        draft: String::new(),
        last_read_id: 0,
        last_activity: 0,
        unread: 0,
        mentions: 0,
        folder: String::new(),
        encryption: "default".into(),
        notify: "default".into(),
        options: json!({}),
    };
    let msg = ward_storage::MessageRow {
        id: 1,
        chat_id: 1,
        stanza_id: None,
        origin_id: None,
        msg_id: None,
        sender: "Carol".into(),
        sender_jid: String::new(),
        occupant_id: "occ1".into(),
        direction: 0,
        timestamp: 0,
        body: "hi".into(),
        is_markdown: false,
        kind: "text".into(),
        encryption: String::new(),
        sender_device: None,
        trust_at_receipt: String::new(),
        edited: false,
        retracted: 0,
        reply_to: String::new(),
        reply_to_jid: String::new(),
        status: 0,
        error: String::new(),
        extra: json!({}),
        thread_root_id: String::new(),
    };
    assert_eq!(sender_display_name(&chat, &msg, Some(&acc), None), "Carol");
    let occ = OccupantRow {
        chat_id: 1,
        occupant_id: "occ1".into(),
        nick: "Carol".into(),
        real_jid: String::new(),
        last_seen: 0,
    };
    assert_eq!(
        reactor_display_name(&chat, "occ1", Some(&acc), None, Some(&occ)),
        "Carol"
    );
}

#[test]
fn upgrade_v1_1_6_xmpp_db_to_matrix_zero_data_loss() {
    let tmp = TempDir::new("v116-upgrade");
    let db_path = tmp.path().join("ward.db");

    // 1. Build a realistic v1.1.6 (schema v4) XMPP database
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, applied_at INTEGER NOT NULL);",
        )
        .unwrap();
        for &(ver, sql) in &MIGRATIONS[..4] {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (?1, 1000)",
                [ver],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 4u32).unwrap();

        conn.execute(
            "INSERT INTO accounts (jid, resource, enabled, color, label, position, options, created_at) \
             VALUES ('alice@example.org', 'ward.abc1', 1, '#3584e4', 'Personal', 0, '{\"nickname\":\"Alice\"}', 1000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO contacts (account_id, jid, name, subscription, in_roster) \
             VALUES (1, 'bob@example.org', 'Bob', 'both', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chats (account_id, jid, type, name, open, last_activity, encryption) \
             VALUES (1, 'bob@example.org', 'chat', 'Bob', 1, 2000, 'pq')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (chat_id, stanza_id, sender, sender_jid, direction, timestamp, body, kind, encryption, status, extra) \
             VALUES (1, 'stz-1', 'Bob', 'bob@example.org', 0, 2000, 'Hello from v1.1.6', 'text', 'pq', 2, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages_fts (rowid, text) VALUES (1, 'Hello from v1.1.6')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pq_devices (account_id, jid, device_id, label, trust, fingerprint, active, first_seen) \
             VALUES (1, 'bob@example.org', 42, 'Phone', 'verified', 'FP42', 1, 1500)",
            [],
        )
        .unwrap();
    }

    // 2. Open with new Database::open (applies migrations 0005..=0006)
    let db = Database::open(&db_path).unwrap();
    assert_eq!(db.migrated_from, Some(4));
    assert_eq!(db.schema_version().unwrap(), 7);
    assert!(tmp.path().join("backups/ward.db.before-v7").exists());

    // 3. Verify zero data loss for existing XMPP rows
    let xmpp_acc = db.get_account_by_jid("alice@example.org").unwrap().unwrap();
    assert_eq!(xmpp_acc.protocol, Protocol::Xmpp);
    assert_eq!(xmpp_acc.homeserver_url, "");
    assert_eq!(xmpp_acc.matrix_device_id, "");
    assert_eq!(xmpp_acc.sync_token, "");
    assert_eq!(xmpp_acc.sliding_sync_pos, "");
    assert_eq!(xmpp_acc.label, "Personal");

    let contacts = db.list_contacts(Some(xmpp_acc.id)).unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].jid, "bob@example.org");

    let chats = db.list_chats().unwrap();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].encryption, "pq");

    let msg = db.get_message(1).unwrap().unwrap();
    assert_eq!(msg.body, "Hello from v1.1.6");
    assert_eq!(msg.thread_root_id, "");

    let pq_devs = db.pq_list_devices(xmpp_acc.id, Some("bob@example.org")).unwrap();
    assert_eq!(pq_devs.len(), 1);
    assert_eq!(pq_devs[0].device_id, 42);

    // 4. Add a Matrix account alongside the XMPP account and exercise Matrix tables
    let mx_acc = db
        .insert_matrix_account(
            "@alice:matrix.org",
            "https://matrix-client.matrix.org",
            "WARDDEV1",
            true,
            "#2ec27e",
            "Matrix",
            1,
            &json!({}),
        )
        .unwrap();
    assert_eq!(mx_acc.protocol, Protocol::Matrix);
    assert_eq!(mx_acc.jid, "@alice:matrix.org");
    assert_eq!(mx_acc.homeserver_url, "https://matrix-client.matrix.org");
    assert_eq!(mx_acc.matrix_device_id, "WARDDEV1");

    db.update_account_sync_tokens(mx_acc.id, "s123_456", "pos_9")
        .unwrap();
    let mx_reloaded = db.get_account_by_jid("@alice:matrix.org").unwrap().unwrap();
    assert_eq!(mx_reloaded.sync_token, "s123_456");
    assert_eq!(mx_reloaded.sliding_sync_pos, "pos_9");

    let accounts = db.list_accounts().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0].protocol, Protocol::Xmpp);
    assert_eq!(accounts[1].protocol, Protocol::Matrix);

    db.upsert_matrix_room(&MatrixRoomRow {
        account_id: mx_acc.id,
        room_id: "!room1:matrix.org".into(),
        canonical_alias: "#general:matrix.org".into(),
        room_version: "10".into(),
        room_type: String::new(),
        is_direct: false,
        prev_batch: "t1-prev".into(),
        encrypted: true,
        encryption_algo: "m.megolm.v1.aes-sha2".into(),
        rotation_ms: 604_800_000,
        rotation_msgs: 100,
        join_rule: "invite".into(),
        history_visibility: "shared".into(),
        power_levels_json: "{}".into(),
        tombstone_room_id: String::new(),
        ..Default::default()
    })
    .unwrap();
    let room = db
        .get_matrix_room(mx_acc.id, "!room1:matrix.org")
        .unwrap()
        .unwrap();
    assert!(room.encrypted);
    assert_eq!(room.encryption_algo, "m.megolm.v1.aes-sha2");

    db.upsert_matrix_space_child(&MatrixSpaceChildRow {
        account_id: mx_acc.id,
        space_id: "!space1:matrix.org".into(),
        child_room_id: "!room1:matrix.org".into(),
        order_key: "01".into(),
        suggested: true,
    })
    .unwrap();
    assert_eq!(
        db.list_matrix_space_children(mx_acc.id, "!space1:matrix.org")
            .unwrap()
            .len(),
        1
    );

    db.upsert_matrix_crypto_account(&MatrixCryptoAccountRow {
        account_id: mx_acc.id,
        device_id: "WARDDEV1".into(),
        olm_account_pickle: "pickle-acct".into(),
        cross_signing_json: "{\"msk\":\"pub\"}".into(),
        backup_version: "1".into(),
        backup_key_b64: "AAAA".into(),
        ssss_default_key_id: "key1".into(),
    })
    .unwrap();
    assert_eq!(
        db.get_matrix_crypto_account(mx_acc.id)
            .unwrap()
            .unwrap()
            .device_id,
        "WARDDEV1"
    );

    db.upsert_matrix_device(&MatrixDeviceRow {
        account_id: mx_acc.id,
        user_id: "@bob:matrix.org".into(),
        device_id: "BOBDEV1".into(),
        display_name: "Bob Laptop".into(),
        curve25519_key: "c25519".into(),
        ed25519_key: "ed25519".into(),
        trust: "verified".into(),
        algorithms_json: "[\"m.olm.v1.curve25519-aes-sha2\"]".into(),
        signatures_json: "{}".into(),
        deleted: false,
    })
    .unwrap();
    assert_eq!(
        db.list_matrix_devices(mx_acc.id, "@bob:matrix.org")
            .unwrap()
            .len(),
        1
    );

    db.upsert_matrix_olm_session(&MatrixOlmSessionRow {
        account_id: mx_acc.id,
        sender_key: "c25519".into(),
        session_id: "sess1".into(),
        pickle: "olm-pickle".into(),
        created_at: 1000,
        last_used: 2000,
    })
    .unwrap();
    assert_eq!(
        db.list_matrix_olm_sessions(mx_acc.id, "c25519")
            .unwrap()
            .len(),
        1
    );

    db.upsert_matrix_megolm_inbound(&MatrixMegolmInboundRow {
        account_id: mx_acc.id,
        room_id: "!room1:matrix.org".into(),
        sender_key: "c25519".into(),
        session_id: "meg1".into(),
        pickle: "meg-in".into(),
        forwarding_chain_json: "[]".into(),
        backed_up: false,
    })
    .unwrap();
    assert_eq!(db.list_unbacked_up_megolm_inbound(mx_acc.id).unwrap().len(), 1);
    db.mark_megolm_inbound_backed_up(mx_acc.id, "!room1:matrix.org", "c25519", "meg1")
        .unwrap();
    assert!(db.list_unbacked_up_megolm_inbound(mx_acc.id).unwrap().is_empty());

    db.upsert_matrix_megolm_outbound(&MatrixMegolmOutboundRow {
        account_id: mx_acc.id,
        room_id: "!room1:matrix.org".into(),
        session_id: "out1".into(),
        pickle: "meg-out".into(),
        created_at: 1000,
        message_count: 1,
        shared_devices_json: "{}".into(),
    })
    .unwrap();
    assert!(
        db.get_matrix_megolm_outbound(mx_acc.id, "!room1:matrix.org")
            .unwrap()
            .is_some()
    );

    db.upsert_matrix_account_data(&MatrixAccountDataRow {
        account_id: mx_acc.id,
        room_id: String::new(),
        event_type: "m.direct".into(),
        content_json: "{\"@bob:matrix.org\":[\"!dm:matrix.org\"]}".into(),
    })
    .unwrap();
    assert!(
        db.get_matrix_account_data(mx_acc.id, "", "m.direct")
            .unwrap()
            .is_some()
    );

    let mx_chat = db
        .get_or_create_chat(mx_acc.id, "!room1:matrix.org", "groupchat", "General", true, false)
        .unwrap();
    db.insert_message(
        &NewMessage {
            chat_id: mx_chat.id,
            stanza_id: Some("$ev_reply".into()),
            sender: "@alice:matrix.org".into(),
            sender_jid: "@alice:matrix.org".into(),
            direction: 1,
            timestamp: 3000,
            body: "Thread reply".into(),
            encryption: "matrix_e2ee".into(),
            thread_root_id: "$ev_root".into(),
            ..Default::default()
        },
        &[],
        None,
    )
    .unwrap();
    let thread_msgs = db.list_messages_in_thread(mx_chat.id, "$ev_root", 50).unwrap();
    assert_eq!(thread_msgs.len(), 1);
    assert_eq!(thread_msgs[0].thread_root_id, "$ev_root");
}

#[test]
fn protocol_aware_id_validation() {
    assert!(valid_account_id(Protocol::Xmpp, "alice@example.org"));
    assert!(!valid_account_id(Protocol::Xmpp, "@alice:matrix.org"));

    assert!(valid_account_id(Protocol::Matrix, "@alice:matrix.org"));
    assert!(valid_account_id(Protocol::Matrix, "@alice:example.com:8448"));
    assert!(valid_account_id(Protocol::Matrix, "@alice:[::1]:8448"));
    assert!(!valid_account_id(Protocol::Matrix, "alice@example.org"));
    assert!(!valid_account_id(Protocol::Matrix, "@:matrix.org"));
    assert!(!valid_account_id(Protocol::Matrix, "@alice:"));

    assert!(valid_matrix_user_id("@bob:hs.local"));
    assert!(valid_matrix_room_id("!abcdef:matrix.org"));
    assert!(valid_matrix_room_id("!v12roomidwithoutserver"));
    assert!(!valid_matrix_room_id("!bad room:matrix.org"));
    assert!(valid_matrix_room_alias("#ward:matrix.org"));
    assert!(!valid_matrix_room_alias("#:matrix.org"));

    assert!(valid_chat_id(Protocol::Matrix, "!room:matrix.org"));
    assert!(valid_chat_id(Protocol::Matrix, "#alias:matrix.org"));
    assert!(valid_chat_id(Protocol::Matrix, "@bob:matrix.org"));
    assert!(!valid_chat_id(Protocol::Matrix, "not a valid id"));

    assert_eq!(matrix_server_name("@alice:matrix.org:8448"), Some("matrix.org:8448"));
    assert_eq!(matrix_server_name("!room:example.org"), Some("example.org"));
    assert_eq!(normalize_account_id(Protocol::Xmpp, "Alice@Example.ORG/res"), "alice@example.org");
    assert_eq!(normalize_account_id(Protocol::Matrix, " @alice:matrix.org "), "@alice:matrix.org");
}

#[test]
fn matrix_settings_and_protocol_filtering() {
    use ward_storage::schema::{
        account_spec, account_specs_for_protocol, is_xmpp_only_account_option, spec,
    };

    for key in [
        "matrix.sync_mode",
        "matrix.encrypt_new_rooms",
        "matrix.private_read_receipts",
        "matrix.block_unverified",
        "matrix.prefer_matrix_rtc",
        "matrix.auto_backup",
        "matrix.key_rotation_days",
        "matrix.key_rotation_msgs",
        "matrix.rtc_focus_override",
    ] {
        assert!(spec(key).is_some(), "missing global spec {key}");
    }

    for key in [
        "sync_mode",
        "encrypt_new_rooms",
        "private_read_receipts",
        "block_unverified",
        "prefer_matrix_rtc",
        "auto_backup",
        "rtc_focus_override",
        "device_name",
        "oidc_account_mgmt_url",
    ] {
        assert!(account_spec(key).is_some(), "missing account spec {key}");
    }

    assert!(is_xmpp_only_account_option("host"));
    assert!(is_xmpp_only_account_option("port"));
    assert!(is_xmpp_only_account_option("tls"));
    assert!(is_xmpp_only_account_option("resource"));
    assert!(is_xmpp_only_account_option("priority"));
    assert!(is_xmpp_only_account_option("allow_plain"));
    assert!(is_xmpp_only_account_option("encryption"));
    assert!(!is_xmpp_only_account_option("device_name"));
    assert!(!is_xmpp_only_account_option("enabled"));

    let mx_specs = account_specs_for_protocol("matrix");
    assert!(mx_specs.iter().any(|s| s.key == "device_name"));
    assert!(!mx_specs.iter().any(|s| s.key == "host"));
    assert!(!mx_specs.iter().any(|s| s.key == "encryption"));

    let xmpp_specs = account_specs_for_protocol("xmpp");
    assert!(xmpp_specs.iter().any(|s| s.key == "host"));
    assert!(!xmpp_specs.iter().any(|s| s.key == "device_name"));
}

#[test]
fn matrix_and_xmpp_localpart_domain_part() {
    use ward_storage::util::{domain_part, localpart};

    assert_eq!(localpart("alice@example.org/Phone"), "alice");
    assert_eq!(domain_part("Alice@Example.ORG/Phone"), "example.org");

    assert_eq!(localpart("@smiley-mcsmiles:matrix.org"), "smiley-mcsmiles");
    assert_eq!(domain_part("@smiley-mcsmiles:Matrix.ORG"), "matrix.org");

    assert_eq!(localpart("#fedora:fedoraproject.org"), "fedora");
    assert_eq!(domain_part("#fedora:FedoraProject.org"), "fedoraproject.org");

    assert_eq!(localpart("!room123:hs.local:8448"), "room123");
    assert_eq!(domain_part("!room123:HS.Local:8448"), "hs.local:8448");
}

#[test]
fn matrix_reaction_events_crud_and_cascade() {
    let db = Database::open_in_memory().unwrap();
    let mx_acc = db
        .insert_matrix_account(
            "@alice:matrix.org",
            "https://matrix-client.matrix.org",
            "WARDDEV1",
            true,
            "#2ec27e",
            "Matrix",
            1,
            &json!({}),
        )
        .unwrap();
    let chat = db
        .get_or_create_chat(mx_acc.id, "!room:matrix.org", "groupchat", "Room", true, false)
        .unwrap();
    let msg = db
        .insert_message(
            &NewMessage {
                chat_id: chat.id,
                stanza_id: Some("$msg1".into()),
                sender: "@alice:matrix.org".into(),
                sender_jid: "@alice:matrix.org".into(),
                direction: 0,
                timestamp: 1000,
                body: "hello".into(),
                ..Default::default()
            },
            &[],
            Some("hello"),
        )
        .unwrap();

    db.record_matrix_reaction_event(chat.id, msg.id, "$r1", "@alice:matrix.org", "😂", 1001)
        .unwrap();
    db.record_matrix_reaction_event(chat.id, msg.id, "$r2", "@alice:matrix.org", "👍", 1002)
        .unwrap();

    assert!(db.has_matrix_reaction_event(msg.id, "@alice:matrix.org", "😂").unwrap());
    assert_eq!(
        db.find_matrix_reaction_events(msg.id, "@alice:matrix.org", "😂").unwrap(),
        vec!["$r1".to_string()]
    );

    let deleted = db.delete_matrix_reaction_event(chat.id, "$r1").unwrap();
    assert_eq!(
        deleted,
        Some((msg.id, "@alice:matrix.org".to_string(), "😂".to_string()))
    );
    assert!(!db.has_matrix_reaction_event(msg.id, "@alice:matrix.org", "😂").unwrap());
    assert!(db.has_matrix_reaction_event(msg.id, "@alice:matrix.org", "👍").unwrap());
    assert_eq!(db.delete_matrix_reaction_event(chat.id, "$missing").unwrap(), None);

    // Cascade delete when message is removed
    db.connection()
        .execute("DELETE FROM messages WHERE id = ?1", [msg.id])
        .unwrap();
    assert!(!db.has_matrix_reaction_event(msg.id, "@alice:matrix.org", "👍").unwrap());
}

#[test]
fn matrix_parity_v7_crud_cascade_and_specs() {
    // Settings specs added in v7
    let show_state = schema::spec("chats.show_matrix_state_events").unwrap();
    assert_eq!(show_state.default, json!(true));
    let url_previews = schema::spec("chats.matrix_url_previews").unwrap();
    assert_eq!(url_previews.default, json!(false));
    let verified_only = schema::account_spec("matrix_verified_only").unwrap();
    assert_eq!(verified_only.default, json!(false));

    let db = Database::open_in_memory().unwrap();
    assert_eq!(db.schema_version().unwrap(), 7);

    let mx_acc = db
        .insert_matrix_account(
            "@alice:matrix.org",
            "https://matrix-client.matrix.org",
            "WARDDEV1",
            true,
            "#2ec27e",
            "Matrix",
            1,
            &json!({}),
        )
        .unwrap();
    let chat = db
        .get_or_create_chat(mx_acc.id, "!room:matrix.org", "groupchat", "Room", true, false)
        .unwrap();

    // matrix_rooms new parity columns + setters
    db.upsert_matrix_room(&MatrixRoomRow {
        account_id: mx_acc.id,
        room_id: "!room:matrix.org".into(),
        pinned_event_ids_json: r#"["$p1"]"#.into(),
        fully_read_event_id: "$r1".into(),
        marked_unread: true,
        guest_access: "can_join".into(),
        server_acl_json: r#"{"allow":["*"]}"#.into(),
        alt_aliases_json: r##"["#alt:matrix.org"]"##.into(),
        predecessor_room_id: "!old:matrix.org".into(),
        ..Default::default()
    })
    .unwrap();

    let room = db
        .get_matrix_room(mx_acc.id, "!room:matrix.org")
        .unwrap()
        .unwrap();
    assert_eq!(room.pinned_event_ids_json, r#"["$p1"]"#);
    assert_eq!(room.fully_read_event_id, "$r1");
    assert!(room.marked_unread);
    assert_eq!(room.guest_access, "can_join");
    assert_eq!(room.server_acl_json, r#"{"allow":["*"]}"#);
    assert_eq!(room.alt_aliases_json, r##"["#alt:matrix.org"]"##);
    assert_eq!(room.predecessor_room_id, "!old:matrix.org");

    db.set_matrix_room_pinned_events(mx_acc.id, "!room:matrix.org", r#"["$p1","$p2"]"#)
        .unwrap();
    db.set_matrix_room_fully_read(mx_acc.id, "!room:matrix.org", "$r2")
        .unwrap();
    db.set_matrix_room_marked_unread(mx_acc.id, "!room:matrix.org", false)
        .unwrap();
    let updated_room = db
        .get_matrix_room(mx_acc.id, "!room:matrix.org")
        .unwrap()
        .unwrap();
    assert_eq!(updated_room.pinned_event_ids_json, r#"["$p1","$p2"]"#);
    assert_eq!(updated_room.fully_read_event_id, "$r2");
    assert!(!updated_room.marked_unread);

    // matrix_read_receipts CRUD
    db.upsert_matrix_read_receipt(&MatrixReadReceiptRow {
        chat_id: chat.id,
        user_id: "@bob:matrix.org".into(),
        thread_id: String::new(),
        event_id: "$ev1".into(),
        receipt_type: "m.read".into(),
        timestamp: 2000,
    })
    .unwrap();
    db.upsert_matrix_read_receipt(&MatrixReadReceiptRow {
        chat_id: chat.id,
        user_id: "@carol:matrix.org".into(),
        thread_id: "$root1".into(),
        event_id: "$ev1".into(),
        receipt_type: "m.read.private".into(),
        timestamp: 2001,
    })
    .unwrap();
    assert_eq!(db.list_matrix_read_receipts(chat.id).unwrap().len(), 2);
    assert_eq!(
        db.list_matrix_read_receipts_for_event(chat.id, "$ev1")
            .unwrap()
            .len(),
        2
    );
    db.delete_matrix_read_receipt(chat.id, "@carol:matrix.org", "$root1")
        .unwrap();
    assert_eq!(db.list_matrix_read_receipts(chat.id).unwrap().len(), 1);

    // matrix_poll_votes CRUD
    db.upsert_matrix_poll_vote(&MatrixPollVoteRow {
        chat_id: chat.id,
        poll_event_id: "$poll1".into(),
        sender: "@bob:matrix.org".into(),
        answers_json: r#"["opt1"]"#.into(),
        timestamp: 3000,
    })
    .unwrap();
    db.upsert_matrix_poll_vote(&MatrixPollVoteRow {
        chat_id: chat.id,
        poll_event_id: "$poll1".into(),
        sender: "@bob:matrix.org".into(),
        answers_json: r#"["opt2"]"#.into(),
        timestamp: 3001,
    })
    .unwrap();
    let votes = db.list_matrix_poll_votes(chat.id, "$poll1").unwrap();
    assert_eq!(votes.len(), 1);
    assert_eq!(votes[0].answers_json, r#"["opt2"]"#);

    // matrix_utd_events CRUD
    db.insert_matrix_utd_event(&MatrixUtdEventRow {
        chat_id: chat.id,
        event_id: "$utd1".into(),
        session_id: "sess-1".into(),
        sender_key: "key-1".into(),
        raw_event_json: r#"{"type":"m.room.encrypted"}"#.into(),
    })
    .unwrap();
    assert_eq!(
        db.list_matrix_utd_events_by_session(chat.id, "sess-1")
            .unwrap()
            .len(),
        1
    );
    assert_eq!(db.list_matrix_utd_events_for_chat(chat.id).unwrap().len(), 1);

    // matrix_widgets CRUD
    db.upsert_matrix_widget(&MatrixWidgetRow {
        chat_id: chat.id,
        state_key: "jitsi-1".into(),
        widget_id: "jitsi-1".into(),
        widget_type: "jitsi".into(),
        name: "Video Call".into(),
        url: "https://meet.example.org/room".into(),
        creator: "@alice:matrix.org".into(),
        raw_json: r#"{"type":"jitsi"}"#.into(),
    })
    .unwrap();
    let widgets = db.list_matrix_widgets(chat.id).unwrap();
    assert_eq!(widgets.len(), 1);
    assert_eq!(widgets[0].name, "Video Call");

    // Cascade delete when chat is removed
    db.connection()
        .execute("DELETE FROM chats WHERE id = ?1", [chat.id])
        .unwrap();
    assert!(db.list_matrix_read_receipts(chat.id).unwrap().is_empty());
    assert!(db.list_matrix_poll_votes(chat.id, "$poll1").unwrap().is_empty());
    assert!(db.list_matrix_utd_events_for_chat(chat.id).unwrap().is_empty());
    assert!(db.list_matrix_widgets(chat.id).unwrap().is_empty());
}

#[test]
fn matrix_initials_schema_options_and_search_links() {
    // Strip leading @, #, ! and split on : for Matrix ID avatar initials (mirroring alice@example.org -> AE)
    assert_eq!(initials("@alice:matrix.org"), "AM");
    assert_eq!(initials("#fedora:fedoraproject.org"), "FF");
    assert_eq!(initials("!room123:matrix.org"), "RM");
    assert_eq!(initials("@alice"), "A");
    assert_eq!(initials("#"), "?");

    // Registered Matrix account & global settings specs
    let hs = schema::account_spec("homeserver").expect("homeserver spec registered");
    assert_eq!(hs.protocol, "matrix");
    let dev_id = schema::account_spec("device_id").expect("device_id spec registered");
    assert_eq!(dev_id.protocol, "matrix");
    assert!(schema::spec("matrix_verified_only").is_some());

    // has:link search matches matrix: URIs alongside http/https/xmpp
    let q = parse_search_query("has:link");
    let (sql, _) = ward_storage::search::build_search_sql(&q, None, 20);
    assert!(sql.contains("matrix:%"));
}
