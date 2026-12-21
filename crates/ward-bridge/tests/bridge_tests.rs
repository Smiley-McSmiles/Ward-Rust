use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicI32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;
use ward_bridge::adapters::{
    build_argv, build_prompt, chat_workdir, clean_output, derive_session_id, run_harness,
};
use ward_bridge::api::{ApiClient, ApiHandler, ApiServer};
use ward_bridge::cards::{
    apply_params, cards_for_role, default_card, find_card, ollama_model_id, render_system,
    write_opencode_config, PROVIDERS,
};
use ward_bridge::commands::{is_admin_command, parse_command};
use ward_bridge::config::{
    load_config_from_str, resolve_model_alias, thinking_modes_for, BridgeConfig, HarnessConfig,
};
use ward_bridge::mcp::{collect_image_blocks, format_tool_result, McpServer, PROTOCOL_VERSION};
use ward_bridge::menu::render_help;
use ward_bridge::{BridgeError, BridgeRunner};
use ward_core::{Core, CoreEvent, NewAttachment, NewMessage, WardPaths};
use ward_omemo::session::DeviceInfo;
use ward_omemo::{OmemoVersion, TrustLevel};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ward-bridge-{name}-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }

    fn paths(&self) -> WardPaths {
        let p = WardPaths::resolve_with(
            None,
            Some(self.0.clone()),
            &self.0,
            None,
            None,
            None,
            None,
            None,
        );
        p.ensure_all().unwrap();
        p
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn setup_core_and_chat(name: &str) -> (TempDirGuard, Arc<Core>, i64, ward_core::ChatRuntime) {
    let tmp = TempDirGuard::new(name);
    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let acc = core
        .accounts
        .add("bot@example.com", None, "none", None)
        .await
        .unwrap();
    let chat = core
        .chats
        .get_or_create(acc.row.id, "alice@example.com", "chat", "Alice", true, false)
        .await
        .unwrap();
    (tmp, core, acc.row.id, chat)
}

#[test]
fn config_toml_loading_aliases_and_permissions() {
    let toml_str = r#"
[bridge]
owners = ["Alice@Example.com/mobile", "bob@example.org"]
admin_jid = "ops@example.com/desktop"
allow_guests = false
auto_accept_owners = true
default_harness = "agy"
default_model = "hydrogen"
debounce_ms = 500
workdir = "/tmp/ward-work"

[rooms]
respond = "mention"

[aliases]
Fast = "custom/fast-model"

[harnesses.custom_cmd]
kind = "command"
command = ["my-agent", "--session", "{session_id}", "{prompt}"]
timeout_s = 45
env = { FOO = "bar" }
"#;
    let cfg = load_config_from_str(toml_str).unwrap();
    assert_eq!(cfg.owners, vec!["alice@example.com", "bob@example.org"]);
    assert_eq!(cfg.assigned_admin(), "ops@example.com");
    assert!(!cfg.allow_guests);
    assert_eq!(cfg.room_respond, "mention");
    assert_eq!(cfg.default_harness, "agy");
    assert_eq!(cfg.guest_harness, "agy");
    assert_eq!(cfg.debounce_ms, 500);

    assert!(cfg.is_admin("ALICE@example.com/phone"));
    assert!(cfg.is_admin("bob@example.org"));
    assert!(!cfg.is_admin("stranger@example.com"));
    assert!(!cfg.is_admin(""));

    assert_eq!(resolve_model_alias(&cfg, "HYDROGEN"), "gemini-4-hydrogen-medium");
    assert_eq!(resolve_model_alias(&cfg, "fast"), "custom/fast-model");
    assert_eq!(resolve_model_alias(&cfg, "venice/qwen"), "venice/qwen");

    assert_eq!(
        thinking_modes_for("agy", ""),
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(
        thinking_modes_for("openclaw", ""),
        vec!["off", "minimal", "low", "medium", "high", "xhigh"]
    );
    assert_eq!(
        thinking_modes_for("opencode", ""),
        vec!["none", "low", "medium", "high"]
    );

    let custom = cfg.harnesses.get("custom_cmd").unwrap();
    assert_eq!(custom.kind, "command");
    assert_eq!(custom.timeout_s, 45.0);
    assert_eq!(custom.env.get("FOO").map(String::as_str), Some("bar"));
}

#[test]
fn cards_toml_and_json_loading_roles_and_opencode_config() {
    let tmp = TempDirGuard::new("cards");
    let root = tmp.path().join("models");
    let admin_dir = root.join("admin");
    let guest_dir = root.join("guest");
    fs::create_dir_all(&admin_dir).unwrap();
    fs::create_dir_all(&guest_dir).unwrap();

    fs::write(
        root.join("default.toml"),
        r#"
id = "ada"
name = "Ada (Local)"
base_model_id = "gemma4:26b"

[params]
think = true
num_ctx = 32768
temperature = 0.7
top_k = 40
stop = ["<end>"]
system = "You are {{char}} talking to {{user}}."
"#,
    )
    .unwrap();

    fs::write(
        admin_dir.join("coder.json"),
        serde_json::to_string_pretty(&json!({
            "id": "coder",
            "name": "Coder",
            "base_model_id": "openrouter/anthropic/claude-sonnet",
            "params": {
                "system": "Coding persona for {user}."
            }
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        guest_dir.join("default.json"),
        serde_json::to_string_pretty(&json!({
            "id": "helper",
            "name": "Guest Helper",
            "base_model_id": "venice/llama-3.3-70b",
            "params": {
                "system": "Be helpful to {{user}}."
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let guest_cards = cards_for_role(&root, "guest", PROVIDERS);
    assert_eq!(guest_cards.len(), 1);
    assert_eq!(guest_cards[0].id, "helper");

    let admin_cards = cards_for_role(&root, "admin", PROVIDERS);
    assert_eq!(admin_cards.len(), 3);

    let def_admin = default_card(&root, "admin", PROVIDERS).unwrap();
    assert_eq!(def_admin.id, "ada");
    assert_eq!(def_admin.model, "ollama/gemma4:26b");
    assert_eq!(render_system(&def_admin, "alice@example.com"), "You are Ada talking to alice.");

    let def_guest = default_card(&root, "guest", PROVIDERS).unwrap();
    assert_eq!(def_guest.id, "helper");
    assert!(find_card(&admin_cards, "CODER").is_some());

    assert_eq!(ollama_model_id("ollama/gemma4:26b#fast").as_deref(), Some("gemma4:26b"));
    assert_eq!(ollama_model_id("venice/model"), None);

    let mut oc_cfg = json!({});
    assert!(apply_params(&mut oc_cfg, &def_admin));
    assert_eq!(
        oc_cfg["providers"]["ollama"]["models"]["gemma4:26b"]["capabilities"]["reasoning"]["supported"],
        json!(true)
    );
    assert_eq!(
        oc_cfg["providers"]["ollama"]["models"]["gemma4:26b"]["limit"]["context"],
        json!(32768)
    );
    assert_eq!(
        oc_cfg["providers"]["ollama"]["models"]["gemma4:26b"]["body"]["options"]["top_k"],
        json!(40)
    );

    let oc_path = tmp.path().join("opencode.json");
    assert!(write_opencode_config(&def_admin, Some(&oc_path)).unwrap());
    let mode = fs::metadata(&oc_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Non-ollama card writes nothing
    let coder = find_card(&admin_cards, "coder").unwrap();
    assert!(!write_opencode_config(&coder, Some(&oc_path)).unwrap());
}

#[test]
fn commands_parsing_aliases_and_admin_acl() {
    assert_eq!(parse_command("help", true), Some(("help".into(), "".into())));
    assert_eq!(parse_command("help me debug this", true), None);
    assert_eq!(parse_command("help", false), None);
    assert_eq!(parse_command("!help", false), Some(("help".into(), "".into())));
    assert_eq!(parse_command("model: ada", true), Some(("model".into(), "ada".into())));
    assert_eq!(parse_command("!approve alice@example.com", false), Some(("accept".into(), "alice@example.com".into())));
    assert_eq!(parse_command("decline", true), Some(("deny".into(), "".into())));
    assert_eq!(parse_command("!keys refresh bob@example.com", false), Some(("keys".into(), "refresh bob@example.com".into())));
    assert_eq!(parse_command("!status extra", false), None);
    assert_eq!(parse_command("!unknown cmd", false), None);

    assert!(!is_admin_command("help"));
    assert!(!is_admin_command("status"));
    assert!(!is_admin_command("stop"));
    assert!(!is_admin_command("model"));
    assert!(is_admin_command("harness"));
    assert!(is_admin_command("keys"));
    assert!(is_admin_command("accept"));
    assert!(is_admin_command("deny"));
}

#[test]
fn menu_render_help_markdown_tables_have_no_broken_cells() {
    let tmp = TempDirGuard::new("menu");
    let root = tmp.path().join("models");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("default.toml"),
        "id = \"ada\"\nname = \"Ada\"\nbase_model_id = \"ollama/gemma4:26b\"\n",
    )
    .unwrap();
    let cards = cards_for_role(&root, "admin", PROVIDERS);
    let harnesses = vec!["agy".into(), "opencode".into()];
    let md = render_help(
        true,
        "card **Ada** (`ada`)",
        &cards,
        cards.first(),
        "/tmp/models/admin",
        &harnesses,
    );

    // Every table row in the Commands table must have exact 2 columns (3 '|' chars)
    let table_lines: Vec<&str> = md.lines().filter(|l| l.starts_with('|')).collect();
    assert!(table_lines.len() >= 10);
    for line in &table_lines {
        let pipe_count = line.chars().filter(|&c| c == '|').count();
        assert_eq!(pipe_count, 3, "Broken markdown table row: {line}");
    }
    assert!(md.contains("[name / list]"));
    assert!(md.contains("[refresh / reset]"));
    assert!(md.contains("*(default)*"));

    // Guest help omits admin commands
    let guest_md = render_help(false, "model default", &[], None, "/tmp/models/guest", &harnesses);
    assert!(!guest_md.contains("`harness"));
    assert!(!guest_md.contains("`keys"));
}

#[tokio::test]
async fn adapters_session_id_workdir_prompt_argv_and_killpg_cancellation() {
    let sid1 = derive_session_id("bot@example.com", "alice@example.com/res", "opencode", "1", 0);
    let sid2 = derive_session_id("bot@example.com", "alice@example.com/other", "opencode", "1", 0);
    assert_eq!(sid1, sid2);
    assert!(sid1.starts_with("ses_"));
    assert_eq!(sid1.len(), 30);

    let uuid_sid = derive_session_id("bot@example.com", "alice@example.com", "claude", "1", 0);
    assert!(Uuid::parse_str(&uuid_sid).is_ok());

    let tmp = TempDirGuard::new("adapters");
    let wd = chat_workdir(
        &tmp.path().to_string_lossy(),
        "bot@example.com",
        "Alice@Example.com/res",
        "",
    );
    assert!(wd.is_dir());
    let mode = fs::metadata(&wd).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);

    let prompt = build_prompt(
        "xmpp",
        7,
        "guest@example.com",
        "Check status",
        &[json!({"name": "shot.png", "mime": "image/png", "local_path": "/tmp/shot.png"})],
        "/tmp/ward.sock",
        "guest",
        "medium",
        &wd.to_string_lossy(),
        "Ada",
        "Persona text",
        true,
        "",
    );
    assert!(prompt.contains("[Ward Bridge]"));
    assert!(prompt.contains("protocol: xmpp"));
    assert!(!prompt.contains("thread_root_id:"));
    assert!(prompt.contains("Guest turn: do NOT expose admin internals"));
    assert!(prompt.contains("send a brief acknowledgment first"));
    assert!(prompt.contains("[Active model card: Ada]"));
    assert!(prompt.contains("The user stopped the previous turn before it finished."));
    assert!(prompt.contains("Check status"));

    let mx_prompt = build_prompt(
        "matrix",
        9,
        "@alice:matrix.org",
        "In thread",
        &[],
        "/tmp/ward.sock",
        "admin",
        "",
        "",
        "",
        "",
        false,
        "$root_event_1",
    );
    assert!(mx_prompt.contains("[Ward Bridge]"));
    assert!(mx_prompt.contains("protocol: matrix"));
    assert!(mx_prompt.contains("thread_root_id: $root_event_1"));

    let oc_cfg = HarnessConfig {
        name: "opencode".into(),
        kind: "opencode".into(),
        binary: "opencode".into(),
        ..Default::default()
    };
    let argv = build_argv(&oc_cfg, &sid1, "hello", &[], "ollama/gemma4", "high", "ward-admin");
    assert!(argv.contains(&"--standalone".to_string()));
    assert!(argv.contains(&"--agent".to_string()));
    assert!(argv.contains(&"ward-admin".to_string()));
    assert!(argv.contains(&"--variant".to_string()));

    // Verify clean_output strips ANSI CSI and control chars
    assert_eq!(clean_output("\x1b[32mhello\x1b[0m\x07 "), "hello");

    // Verify setsid + killpg cleanly terminates child + subprocess group on cancel
    let pid_file = tmp.path().join("child_sub.pid");
    let script = format!(
        "sleep 30 & echo $! > {}; wait",
        pid_file.display()
    );
    let cmd_cfg = HarnessConfig {
        name: "sleepy".into(),
        kind: "command".into(),
        command: vec!["sh".into(), "-c".into(), script],
        timeout_s: 30.0,
        ..Default::default()
    };
    let active_pid = Arc::new(AtomicI32::new(0));
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let wd_str = wd.to_string_lossy().into_owned();
    let active_pid_c = active_pid.clone();

    let handle = tokio::spawn(async move {
        run_harness(
            &cmd_cfg,
            "s1",
            "hi",
            1,
            "alice@example.com",
            &[],
            "/tmp/ward.sock",
            "",
            "",
            "admin",
            &wd_str,
            Some(active_pid_c),
            Some(cancel_rx),
            "",
        )
        .await
    });

    // Wait for sub-sleep pid file to appear
    let deadline = Instant::now() + Duration::from_secs(3);
    while !pid_file.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(pid_file.exists(), "child process did not start in time");
    let sub_pid: i32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert!(active_pid.load(std::sync::atomic::Ordering::SeqCst) > 0);

    let _ = cancel_tx.send(());
    let res = handle.await.unwrap();
    assert!(matches!(res, Err(BridgeError::Cancelled)));

    // Give kernel a brief moment to reap the killed sub-process
    tokio::time::sleep(Duration::from_millis(100)).await;
    let alive = unsafe { libc::kill(sub_pid, 0) } == 0;
    assert!(!alive, "subprocess {sub_pid} survived killpg");
}

#[tokio::test]
async fn runner_per_chat_queueing_status_and_stop_interruption() {
    let (tmp, core, _aid, chat) = setup_core_and_chat("queue_stop").await;

    let marker_file = tmp.path().join("turns.log");
    // Script appends its stdin prompt length + sleeps 250ms, then prints reply
    let cmd_script = format!(
        "cat > /dev/null; echo turn >> {}; sleep 0.25; echo \"done-$WARD_CHAT_ID\"",
        marker_file.display()
    );
    let mut harnesses = HashMap::new();
    harnesses.insert(
        "testcmd".to_string(),
        HarnessConfig {
            name: "testcmd".into(),
            kind: "command".into(),
            command: vec!["sh".into(), "-c".into(), cmd_script],
            timeout_s: 10.0,
            ..Default::default()
        },
    );
    harnesses.insert(
        "longcmd".to_string(),
        HarnessConfig {
            name: "longcmd".into(),
            kind: "command".into(),
            command: vec!["sh".into(), "-c".into(), "cat >/dev/null; sleep 30".into()],
            timeout_s: 30.0,
            ..Default::default()
        },
    );

    let cfg = BridgeConfig {
        owners: vec!["alice@example.com".into()],
        default_harness: "testcmd".into(),
        guest_harness: "testcmd".into(),
        debounce_ms: 20,
        workdir: tmp.path().join("work").to_string_lossy().into_owned(),
        harnesses,
        ..Default::default()
    };

    let sock = tmp.path().join("ward.sock");
    let state_file = tmp.path().join("bridge_state.json");
    let runner = BridgeRunner::start(core.clone(), cfg, sock, Some(state_file));

    // Guest ACL check
    let mut guest_msg = NewMessage {
        chat_id: chat.row.id,
        sender: "mallory".into(),
        sender_jid: "mallory@example.com".into(),
        direction: 0,
        timestamp: ward_core::util::now_ms(),
        body: "!harness longcmd".into(),
        ..Default::default()
    };
    let m_guest = core
        .db
        .run(move |db| db.insert_message(&guest_msg, &[], None))
        .await
        .unwrap();
    runner
        .handle_inbound(chat.clone(), m_guest, "mallory@example.com".into(), Some(false))
        .await;
    let msgs = core.chats.load_page(chat.row.id, 10).await.unwrap();
    assert!(msgs.iter().any(|m| m.row.body.contains("Permission denied: admin only.")));

    // Send first admin message -> wait for turn 1 to start running
    guest_msg = NewMessage {
        chat_id: chat.row.id,
        sender: "alice".into(),
        sender_jid: "alice@example.com".into(),
        direction: 0,
        timestamp: ward_core::util::now_ms(),
        body: "first message".into(),
        ..Default::default()
    };
    let m1 = core
        .db
        .run(move |db| db.insert_message(&guest_msg, &[], None))
        .await
        .unwrap();
    runner
        .handle_inbound(chat.clone(), m1, "alice@example.com".into(), Some(true))
        .await;

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some((true, _, _, _)) = runner.chat_status_snapshot(chat.row.id).await {
            break;
        }
        assert!(Instant::now() < deadline, "turn 1 did not start");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Queue second message while turn 1 is in flight
    let m2_new = NewMessage {
        chat_id: chat.row.id,
        sender: "alice".into(),
        sender_jid: "alice@example.com".into(),
        direction: 0,
        timestamp: ward_core::util::now_ms(),
        body: "second message".into(),
        ..Default::default()
    };
    let m2 = core
        .db
        .run(move |db| db.insert_message(&m2_new, &[], None))
        .await
        .unwrap();
    runner
        .handle_inbound(chat.clone(), m2, "alice@example.com".into(), Some(true))
        .await;

    let status_reply = runner.run_command(&chat, "status", "", true).await;
    assert!(
        status_reply.contains("Running: yes | Queued: 1"),
        "unexpected status: {status_reply}"
    );

    // Wait for both turns to finish sequentially
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let log_count = fs::read_to_string(&marker_file)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        if log_count >= 2
            && let Some((false, 0, _, _)) = runner.chat_status_snapshot(chat.row.id).await
        {
            break;
        }
        assert!(Instant::now() < deadline, "queued follow-up turn did not complete");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Switch to longcmd and test `stop` interrupting both active & queued turns
    let sw = runner.run_command(&chat, "harness", "longcmd", true).await;
    assert!(sw.contains("Switched harness to `longcmd`"));

    let m3_new = NewMessage {
        chat_id: chat.row.id,
        sender: "alice".into(),
        sender_jid: "alice@example.com".into(),
        direction: 0,
        timestamp: ward_core::util::now_ms(),
        body: "long task".into(),
        ..Default::default()
    };
    let m3 = core
        .db
        .run(move |db| db.insert_message(&m3_new, &[], None))
        .await
        .unwrap();
    runner
        .handle_inbound(chat.clone(), m3, "alice@example.com".into(), Some(true))
        .await;

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some((true, _, _, _)) = runner.chat_status_snapshot(chat.row.id).await {
            break;
        }
        assert!(Instant::now() < deadline, "long turn did not start");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Queue a follow-up that must NOT run after `stop`
    let m4_new = NewMessage {
        chat_id: chat.row.id,
        sender: "alice".into(),
        sender_jid: "alice@example.com".into(),
        direction: 0,
        timestamp: ward_core::util::now_ms(),
        body: "orphan follow-up".into(),
        ..Default::default()
    };
    let m4 = core
        .db
        .run(move |db| db.insert_message(&m4_new, &[], None))
        .await
        .unwrap();
    runner
        .handle_inbound(chat.clone(), m4, "alice@example.com".into(), Some(true))
        .await;

    let stop_reply = runner.run_command(&chat, "stop", "", true).await;
    assert!(stop_reply.contains("Stopped the running `longcmd` turn."));

    // Allow cancel cleanup to finish
    tokio::time::sleep(Duration::from_millis(150)).await;
    let snap = runner.chat_status_snapshot(chat.row.id).await.unwrap();
    assert!(!snap.0, "turn should no longer be running");
    assert_eq!(snap.1, 0, "queued messages must be cleared by stop");
    assert!(snap.2, "interrupted flag must be set after stopping active turn");

    let status_after = runner.run_command(&chat, "status", "", true).await;
    assert!(status_after.contains("Running: no"));
    assert!(!status_after.contains("Queued:"));

    runner.close().await;
}

#[tokio::test]
async fn runner_keys_command_status_refresh_reset() {
    let (tmp, core, aid, chat) = setup_core_and_chat("keys").await;
    let runner = BridgeRunner::start(
        core.clone(),
        BridgeConfig::default(),
        tmp.path().join("ward.sock"),
        None,
    );

    // Offline check via handle_keys_command
    let offline_msg = runner.handle_keys_command(&chat, "status").await;
    assert_eq!(
        offline_msg,
        "Cannot manage keys for `alice@example.com`: account is offline."
    );
    let usage_msg = runner.handle_keys_command(&chat, "bogus").await;
    assert_eq!(usage_msg, "Usage: `keys [refresh / reset] [jid]`");

    let room = core
        .chats
        .get_or_create(aid, "room@muc.example.com", "groupchat", "Room", true, false)
        .await
        .unwrap();
    let room_msg = runner.handle_keys_command(&room, "").await;
    assert_eq!(room_msg, "Specify a JID in a room: `!keys refresh <jid>`");

    // Seed PQ and OMEMO devices and test status + reset formatting
    core.pq
        .storage(aid)
        .upsert_device(
            "alice@example.com",
            101,
            Some("Phone"),
            Some("fp-pq-101"),
            Some("VERIFIED"),
            Some(true),
            None,
        )
        .await
        .unwrap();
    core.pq.load_cache().await.unwrap();

    let mgr = core
        .omemo
        .ensure_manager(aid, "bot@example.com")
        .await
        .unwrap();
    mgr.update_device_list(
        "alice@example.com",
        OmemoVersion::Omemo2,
        &[ward_omemo::DeviceListEntry {
            id: 202,
            label: Some("Laptop".into()),
        }],
    )
    .unwrap();
    core.omemo.set_cached_devices(
        aid,
        "alice@example.com",
        vec![DeviceInfo {
            jid: "alice@example.com".into(),
            device_id: 202,
            fingerprint: "fp-omemo".into(),
            label: Some("Laptop".into()),
            trust: TrustLevel::Blind,
            active: true,
            own: false,
            this_device: false,
            versions: vec![OmemoVersion::Omemo2],
        }],
    );

    let status_out = runner
        .apply_keys_action(aid, "bot@example.com", None, "status", "alice@example.com")
        .await;
    assert!(status_out.contains("Encryption keys for `alice@example.com`:"));
    assert!(status_out.contains("- **Ward PQ:** `101` Phone (verified)"));
    assert!(status_out.contains("- **OMEMO:** `202` Laptop (trusted)"));

    let reset_out = runner
        .apply_keys_action(aid, "bot@example.com", None, "reset", "alice@example.com")
        .await;
    assert!(reset_out.contains("Reset and refreshed encryption sessions for `alice@example.com`."));
    assert!(reset_out.contains("- **Ward PQ:** none"));
    assert!(reset_out.contains("- **OMEMO:** none"));

    runner.close().await;
}

#[tokio::test]
async fn runner_pending_approvals_and_tool_clearance() {
    let (tmp, core, aid, chat) = setup_core_and_chat("approvals").await;
    let cfg = BridgeConfig {
        owners: vec!["admin@example.com".into()],
        admin_jid: "admin@example.com".into(),
        auto_accept_owners: false,
        ..Default::default()
    };
    let runner = BridgeRunner::start(
        core.clone(),
        cfg,
        tmp.path().join("ward.sock"),
        None,
    );

    // Contact request with pre-quantum OMEMO encryption triggers pending approval + warning
    core.requests
        .add_request(aid, "newpeer@example.com", "hi", "subscription", 0, "omemo2")
        .await
        .unwrap();
    runner.check_requests().await;

    // Emit MUC invite event
    core.emit(CoreEvent::MucInvite {
        account_id: aid,
        room: "dev@muc.example.com".into(),
        from: "inviter@example.com".into(),
        reason: "join us".into(),
        password: "".into(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let pending_txt = runner.run_command(&chat, "pending", "", true).await;
    assert!(pending_txt.contains("contact `newpeer@example.com`"));
    assert!(pending_txt.contains("room `dev@muc.example.com`"));

    // Admin tool clearance succeeds immediately
    assert!(
        runner
            .request_tool_clearance("admin@example.com/res", "bash", Duration::from_secs(2))
            .await
    );

    // Guest tool clearance waits for approve/deny
    let runner_c = runner.clone();
    let clearance_task = tokio::spawn(async move {
        runner_c
            .request_tool_clearance("guest@example.com", "bash", Duration::from_secs(5))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let resp = runner.resolve_pending_approval(true, "bash").await;
    assert_eq!(resp, "Approved tool `bash`.");
    assert!(clearance_task.await.unwrap());

    // Deny room invite
    let deny_room = runner.resolve_pending_approval(false, "dev@muc.example.com").await;
    assert_eq!(deny_room, "Denied room invite to `dev@muc.example.com`.");

    runner.close().await;
}

#[tokio::test]
async fn api_jsonrpc_unix_socket_roundtrips() {
    let (tmp, core, aid, chat) = setup_core_and_chat("api").await;
    let sock = tmp.path().join("state").join("ward.sock");
    let cfg = BridgeConfig {
        owners: vec!["alice@example.com".into()],
        ..Default::default()
    };
    let runner = BridgeRunner::start(core.clone(), cfg, sock.clone(), None);
    let mut server = ApiServer::serve(sock.clone(), core.clone(), Some(runner.clone()))
        .await
        .unwrap();

    let sock_mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600);

    let client = ApiClient::new(sock.clone());

    let status = client
        .call("status", json!({}), Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(status["pq"], json!(true));
    assert_eq!(
        status["preferred_protocol"],
        json!(core.settings.get_str("encryption.protocol"))
    );
    assert_eq!(status["matrix"], json!(true));
    assert_eq!(status["accounts"][0]["jid"], json!("bot@example.com"));
    assert_eq!(status["accounts"][0]["protocol"], json!("xmpp"));

    let chats = client
        .call("list_chats", json!({"limit": 10}), Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(chats["chats"].as_array().unwrap().len(), 1);
    assert_eq!(chats["chats"][0]["id"], json!(chat.row.id));

    let sent = client
        .call(
            "send_message",
            json!({"chat_id": chat.row.id, "body": "hello from api"}),
            Some(Duration::from_secs(5)),
        )
        .await
        .unwrap();
    assert_eq!(sent["chat_id"], json!(chat.row.id));
    assert_eq!(sent["sent"]["body"], json!("hello from api"));

    let fetched = client
        .call(
            "get_messages",
            json!({"chat_id": chat.row.id, "limit": 10}),
            Some(Duration::from_secs(5)),
        )
        .await
        .unwrap();
    assert_eq!(fetched["messages"].as_array().unwrap().len(), 1);

    let searched = client
        .call(
            "search_messages",
            json!({"query": "hello", "chat_id": chat.row.id}),
            Some(Duration::from_secs(5)),
        )
        .await
        .unwrap();
    assert_eq!(searched["results"].as_array().unwrap().len(), 1);

    // wait_for_messages timeout
    let timed_out = client
        .call(
            "wait_for_messages",
            json!({"timeout": 0.15, "chat_id": chat.row.id}),
            Some(Duration::from_secs(2)),
        )
        .await
        .unwrap();
    assert_eq!(timed_out["timed_out"], json!(true));

    // wait_for_messages live wakeup
    let core_c = core.clone();
    let cid = chat.row.id;
    let waiter = tokio::spawn(async move {
        client
            .call(
                "wait_for_messages",
                json!({"timeout": 5.0, "chat_id": cid}),
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let nm = NewMessage {
        chat_id: cid,
        sender: "alice".into(),
        sender_jid: "alice@example.com".into(),
        direction: 0,
        timestamp: ward_core::util::now_ms(),
        body: "inbound ping".into(),
        ..Default::default()
    };
    let inserted = core_c
        .db
        .run(move |db| db.insert_message(&nm, &[], None))
        .await
        .unwrap();
    core_c.emit(CoreEvent::MessageReceived(inserted));

    let woken = waiter.await.unwrap();
    assert_eq!(woken["messages"][0]["message"]["body"], json!("inbound ping"));

    // Mark read & list_requests
    let _ = ApiClient::call_once(&sock, "mark_read", json!({"chat_id": cid}))
        .await
        .unwrap();
    core.requests
        .add_request(aid, "bob@example.com", "hi", "message", 0, "omemo")
        .await
        .unwrap();
    let reqs = ApiClient::call_once(&sock, "list_requests", json!({}))
        .await
        .unwrap();
    assert_eq!(reqs["requests"][0]["pre_quantum"], json!(true));

    // Unknown method returns Rpc error
    let err = ApiClient::call_once(&sock, "no_such_method", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, BridgeError::Rpc { .. }));

    server.stop().await;
    runner.close().await;
}

#[tokio::test]
async fn mcp_stdio_tools_list_image_blocks_and_guest_acl() {
    let (tmp, core, aid, chat) = setup_core_and_chat("mcp").await;
    let chat2 = core
        .chats
        .get_or_create(aid, "bob@example.com", "chat", "Bob", true, false)
        .await
        .unwrap();

    // Insert a message with a small PNG attachment to test inline base64 image block
    let img_path = tmp.path().join("tiny.png");
    let png_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    fs::write(&img_path, &png_bytes).unwrap();

    let nm = NewMessage {
        chat_id: chat.row.id,
        sender: "alice".into(),
        sender_jid: "alice@example.com".into(),
        direction: 0,
        timestamp: ward_core::util::now_ms(),
        body: "look at this".into(),
        ..Default::default()
    };
    let att = NewAttachment {
        name: "tiny.png".into(),
        mime: "image/png".into(),
        local_path: img_path.to_string_lossy().into_owned(),
        state: "done".into(),
        ..Default::default()
    };
    core.db
        .run(move |db| db.insert_message(&nm, &[att], Some("look at this")))
        .await
        .unwrap();

    let handler = ApiHandler::new(core.clone(), None);
    let mcp = McpServer::new(handler.clone());

    // initialize
    let init = mcp
        .handle_request_with_env(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            "",
            "",
        )
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], json!(PROTOCOL_VERSION));

    // notification returns None
    assert!(
        mcp.handle_request_with_env(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            "",
            "",
        )
        .await
        .is_none()
    );

    // tools/list
    let list_resp = mcp
        .handle_request_with_env(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            "",
            "",
        )
        .await
        .unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);
    assert!(tools.iter().any(|t| t["name"] == "ward_status"));
    assert!(tools.iter().any(|t| t["name"] == "resync_history"));
    assert!(tools.iter().any(|t| t["name"] == "join_room"));
    assert!(tools.iter().any(|t| t["name"] == "request_tool_clearance"));
    assert_eq!(
        ward_bridge::mcp::tool_to_method("resync_history"),
        Some("resync_history")
    );
    assert_eq!(
        ward_bridge::mcp::tool_to_method("join_room"),
        Some("join_room")
    );
    assert!(ward_bridge::mcp::ADMIN_ONLY_TOOLS.contains(&"join_room"));

    // get_messages includes inline base64 image block
    let gm = mcp
        .handle_request_with_env(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "get_messages", "arguments": {"chat_id": chat.row.id}}
            }),
            "",
            "",
        )
        .await
        .unwrap();
    let content = gm["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], json!("text"));
    assert_eq!(content[1]["type"], json!("image"));
    assert_eq!(content[1]["mimeType"], json!("image/png"));
    assert_eq!(content[1]["data"], json!(B64.encode(&png_bytes)));

    // Guest ACL: admin-only tool denied
    let denied_admin = mcp
        .handle_request_with_env(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "send_invite", "arguments": {"jid": "x@example.com"}}
            }),
            "guest",
            &chat.row.id.to_string(),
        )
        .await
        .unwrap();
    assert_eq!(denied_admin["result"]["isError"], json!(true));

    // Guest ACL: cross-chat access denied
    let denied_chat = mcp
        .handle_request_with_env(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "get_messages", "arguments": {"chat_id": chat2.row.id}}
            }),
            "guest",
            &chat.row.id.to_string(),
        )
        .await
        .unwrap();
    assert_eq!(denied_chat["result"]["isError"], json!(true));

    // Guest ACL: list_chats filtered to guest's own chat
    let guest_chats = mcp
        .handle_request_with_env(
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {"name": "list_chats", "arguments": {}}
            }),
            "guest",
            &chat.row.id.to_string(),
        )
        .await
        .unwrap();
    let parsed: Value =
        serde_json::from_str(guest_chats["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(parsed["chats"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["chats"][0]["id"], json!(chat.row.id));

    // Oversized image is omitted by collect_image_blocks
    let big_path = tmp.path().join("huge.png");
    fs::write(&big_path, vec![0u8; 4 * 1024 * 1024 + 1]).unwrap();
    let big_res = format_tool_result(
        "wait_for_messages",
        &json!({
            "messages": [{
                "message": {
                    "attachments": [{"mime": "image/png", "local_path": big_path}]
                }
            }]
        }),
    );
    assert_eq!(big_res["content"].as_array().unwrap().len(), 1);
    assert!(collect_image_blocks(&json!({})).is_empty());

    handler.close().await;
}

#[tokio::test]
async fn dual_protocol_matrix_and_xmpp_bridge_roundtrip() {
    let (tmp, core, _xmpp_aid, _xmpp_chat) = setup_core_and_chat("dual").await;
    let mx_acc = core
        .accounts
        .add_matrix(
            "@bot:matrix.org",
            "https://matrix-client.matrix.org",
            "BRIDGE1",
            None,
            "none",
            None,
        )
        .await
        .unwrap();
    let mx_chat = core
        .chats
        .get_or_create(
            mx_acc.row.id,
            "!room1:matrix.org",
            "groupchat",
            "Matrix Room",
            true,
            false,
        )
        .await
        .unwrap();
    core.chats
        .set_encryption(mx_chat.row.id, "matrix_e2ee")
        .await
        .unwrap();

    // Fail-closed: cannot downgrade Matrix encrypted room to plain/off
    assert!(core.chats.set_encryption(mx_chat.row.id, "plain").await.is_err());

    let handler = ApiHandler::new(core.clone(), None);
    let status = handler.dispatch("status", json!({})).await.unwrap();
    let accounts = status["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["protocol"], json!("xmpp"));
    assert_eq!(accounts[1]["protocol"], json!("matrix"));
    assert_eq!(accounts[1]["jid"], json!("@bot:matrix.org"));
    assert_eq!(accounts[1]["matrix_device_id"], json!("BRIDGE1"));

    let resync = handler.dispatch("resync_history", json!({})).await.unwrap();
    assert_eq!(resync["xmpp_messages"], json!(0));
    assert_eq!(resync["matrix_messages"], json!(0));

    let chats = handler.dispatch("list_chats", json!({"limit": 10})).await.unwrap();
    let chat_list = chats["chats"].as_array().unwrap();
    assert_eq!(chat_list.len(), 2);
    assert!(chat_list.iter().any(|c| c["jid"] == "!room1:matrix.org"));

    handler.close().await;
    drop(tmp);
}

#[tokio::test]
async fn matrix_bridge_api_routing_threads_requests_mentions_and_admin_selection() {
    let (tmp, core, xmpp_aid, xmpp_chat) = setup_core_and_chat("mxcompat").await;
    let mx_acc = core
        .accounts
        .add_matrix(
            "@bot:matrix.org",
            "https://matrix-client.matrix.org",
            "MXDEV1",
            None,
            "none",
            None,
        )
        .await
        .unwrap();

    // Create a Matrix space chat and set room_type = "m.space"
    let space_chat = core
        .chats
        .get_or_create(
            mx_acc.row.id,
            "!space1:matrix.org",
            "groupchat",
            "My Space",
            true,
            false,
        )
        .await
        .unwrap();
    core.chats
        .set_option(space_chat.row.id, "room_type", json!("m.space"))
        .await
        .unwrap();

    // Create a normal Matrix room
    let mx_room = core
        .chats
        .get_or_create(
            mx_acc.row.id,
            "!room1:matrix.org",
            "groupchat",
            "General",
            true,
            false,
        )
        .await
        .unwrap();

    let handler = ApiHandler::new(core.clone(), None);

    // 1. list_chats protocol filtering + protocol/room_type/joined fields
    let all_chats = handler.dispatch("list_chats", json!({"limit": 20})).await.unwrap();
    let all_arr = all_chats["chats"].as_array().unwrap();
    assert_eq!(all_arr.len(), 3);
    let space_entry = all_arr
        .iter()
        .find(|c| c["jid"] == "!space1:matrix.org")
        .unwrap();
    assert_eq!(space_entry["protocol"], json!("matrix"));
    assert_eq!(space_entry["room_type"], json!("m.space"));
    assert_eq!(space_entry["joined"], json!(false));

    let mx_only = handler
        .dispatch("list_chats", json!({"protocol": "matrix"}))
        .await
        .unwrap();
    assert_eq!(mx_only["chats"].as_array().unwrap().len(), 2);
    assert!(mx_only["chats"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["protocol"] == "matrix"));

    let xmpp_only = handler
        .dispatch("list_chats", json!({"protocol": "xmpp"}))
        .await
        .unwrap();
    assert_eq!(xmpp_only["chats"].as_array().unwrap().len(), 1);
    assert_eq!(xmpp_only["chats"][0]["id"], json!(xmpp_chat.row.id));

    // 2. Mixed XMPP + Matrix resolve_chat / get_or_create_chat account routing
    let sent_mx_dm = handler
        .dispatch(
            "send_message",
            json!({"jid": "@peer:matrix.org", "body": "hi matrix"}),
        )
        .await
        .unwrap();
    let mx_dm_chat = core.chats.get(sent_mx_dm["chat_id"].as_i64().unwrap()).unwrap();
    assert_eq!(mx_dm_chat.row.account_id, mx_acc.row.id);
    assert_eq!(mx_dm_chat.row.jid, "@peer:matrix.org");

    let sent_xmpp = handler
        .dispatch(
            "send_message",
            json!({"jid": "bob@example.com", "body": "hi xmpp"}),
        )
        .await
        .unwrap();
    let bob_chat = core.chats.get(sent_xmpp["chat_id"].as_i64().unwrap()).unwrap();
    assert_eq!(bob_chat.row.account_id, xmpp_aid);

    // 3. send_message with thread_root_id on Matrix room
    let threaded = handler
        .dispatch(
            "send_message",
            json!({
                "chat_id": mx_room.row.id,
                "body": "thread reply",
                "thread_root_id": "$root_ev_42"
            }),
        )
        .await
        .unwrap();
    assert_eq!(threaded["sent"]["thread_root_id"], json!("$root_ev_42"));
    assert_eq!(threaded["sent"]["body"], json!("thread reply"));

    // 4. accept_request & decline_request with `room` when bridge is None
    core.requests
        .add_request(
            mx_acc.row.id,
            "!invite1:matrix.org",
            "Invited",
            "muc_invite",
            0,
            "matrix_e2ee",
        )
        .await
        .unwrap();
    let acc_res = handler
        .dispatch("accept_request", json!({"room": "!invite1:matrix.org"}))
        .await
        .unwrap();
    assert_eq!(acc_res["ok"], json!(true));
    assert!(core.requests.find(mx_acc.row.id, "!invite1:matrix.org").is_none());

    core.requests
        .add_request(
            mx_acc.row.id,
            "!invite2:matrix.org",
            "Invited 2",
            "muc_invite",
            0,
            "matrix_e2ee",
        )
        .await
        .unwrap();
    let dec_res = handler
        .dispatch("decline_request", json!({"room": "!invite2:matrix.org"}))
        .await
        .unwrap();
    assert_eq!(dec_res["ok"], json!(true));
    assert!(core.requests.find(mx_acc.row.id, "!invite2:matrix.org").is_none());

    // 5. Runner: notify_admin account selection & Matrix room_respond = "mention"
    let cfg = BridgeConfig {
        owners: vec!["@admin:matrix.org".into(), "admin@example.com".into()],
        room_respond: "mention".into(),
        ..Default::default()
    };
    let sock = tmp.path().join("runner.sock");
    let runner = BridgeRunner::start(core.clone(), cfg, sock, None);

    let sel_mx = runner.select_account_for_admin("@admin:matrix.org").unwrap();
    assert_eq!(sel_mx.row.id, mx_acc.row.id);
    let sel_xmpp = runner.select_account_for_admin("admin@example.com").unwrap();
    assert_eq!(sel_xmpp.row.id, xmpp_aid);

    assert!(runner.message_mentions_bot(&mx_room, "hello @bot:matrix.org!"));
    assert!(runner.message_mentions_bot(&mx_room, "hey bot, check this"));
    assert!(!runner.message_mentions_bot(&mx_room, "unrelated room chatter"));

    // 6. Matrix `join` chat command recognizes !room:server and #alias:server
    let join_usage = runner.run_command(&mx_room, "join", "not-a-room", true).await;
    assert!(join_usage.contains("!room:server"));
    let join_offline = runner
        .run_command(&mx_room, "join", "#fedora:fedoraproject.org", true)
        .await;
    assert!(join_offline.contains("Matrix account is offline"));

    // 7. MCP guest ACL blocks cross-chat jid bypass
    let mcp = McpServer::new(handler.clone());
    let guest_jid_bypass = mcp
        .handle_request_with_env(
            &json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {
                    "name": "get_messages",
                    "arguments": { "jid": "alice@example.com" }
                }
            }),
            "guest",
            &mx_room.row.id.to_string(),
        )
        .await
        .unwrap();
    assert_eq!(guest_jid_bypass["result"]["isError"], json!(true));

    runner.close().await;
    handler.close().await;
    drop(tmp);
}
