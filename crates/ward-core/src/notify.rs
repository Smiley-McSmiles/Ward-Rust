//! Desktop notifications decision engine (`Notifier`) and D-Bus `org.freedesktop.Notifications`
//! dispatch via `zbus` (mirrors `ward/core/notify.py`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use regex::Regex;
use tracing::debug;
use ward_markup::preview_text as markup_preview_text;
use ward_storage::schema;
use zbus::Variant;

use crate::Core;
use crate::models::{ChatRuntime, CoreEvent, MessageView, Notification};
use crate::util;

pub struct Notifier {
    core: Weak<Core>,
    pending: RwLock<HashMap<i64, usize>>,
    dbus_ids: RwLock<HashMap<String, u32>>,
    last_sound_at: Mutex<Option<Instant>>,
}

impl Notifier {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            pending: RwLock::new(HashMap::new()),
            dbus_ids: RwLock::new(HashMap::new()),
            last_sound_at: Mutex::new(None),
        }
    }

    /// Returns `true` if a message notification sound is allowed at `now` according to
    /// `notify.sound_cooldown` (in seconds; 0 disables throttling), updating the timestamp
    /// when allowed so rapid bursts only play one sound.
    pub fn allow_sound_at(&self, now: Instant) -> bool {
        let cooldown_secs = self
            .core()
            .map(|c| c.settings.get_i64("notify.sound_cooldown").max(0) as u64)
            .unwrap_or(2);
        if cooldown_secs == 0 {
            return true;
        }
        let min_gap = Duration::from_secs(cooldown_secs);
        let mut guard = self.last_sound_at.lock().unwrap();
        if let Some(prev) = *guard
            && now.saturating_duration_since(prev) < min_gap
        {
            return false;
        }
        *guard = Some(now);
        true
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn quiet_now(&self) -> bool {
        let Some(core) = self.core() else {
            return false;
        };
        let range = core.settings.get_str("notify.quiet_hours");
        let now = chrono::Local::now();
        use chrono::Timelike;
        let minutes = (now.hour() * 60 + now.minute()) as u16;
        schema::in_time_range(&range, minutes)
    }

    pub fn mentions_me(
        &self,
        chat: &ChatRuntime,
        body: &str,
        my_nick: &str,
        mention_uris: &[String],
    ) -> bool {
        if chat.row.chat_type != "groupchat" || body.is_empty() {
            return false;
        }
        let Some(core) = self.core() else {
            return false;
        };
        let mut words = core.settings.get_string_list("notify.highlight_words");
        if !my_nick.is_empty() {
            words.push(my_nick.to_string());
        }
        for w in words {
            if w.is_empty() {
                continue;
            }
            let pat = format!(r"(?i)(?:^|[^\w@])@?{}(?:$|[^\w])", regex::escape(&w));
            if let Ok(re) = Regex::new(&pat)
                && re.is_match(body)
            {
                return true;
            }
        }
        let own_jid = core
            .accounts
            .get(chat.row.account_id)
            .map(|a| format!("xmpp:{}", a.row.jid))
            .unwrap_or_default();
        for uri in mention_uris {
            if (!own_jid.is_empty() && uri == &own_jid)
                || (!my_nick.is_empty() && uri.ends_with(&format!("/{my_nick}")))
            {
                return true;
            }
        }
        false
    }

    fn group_policy(&self, chat: &ChatRuntime) -> String {
        if matches!(chat.row.notify.as_str(), "all" | "mentions" | "none") {
            return chat.row.notify.clone();
        }
        self.core()
            .map(|c| c.settings.get_str("notify.groups"))
            .unwrap_or_else(|| "mentions".to_string())
    }

    pub fn on_message_received(&self, chat: &ChatRuntime, msg: &MessageView, mode: &str) {
        let Some(core) = self.core() else {
            return;
        };
        if mode == "scrollback"
            || msg.row.direction == 1
            || msg.row.kind == "system"
            || msg.row.retracted != 0
        {
            return;
        }
        if msg
            .row
            .extra
            .get("silent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return;
        }
        if !core.settings.get_bool("notify.enabled") {
            return;
        }
        if core.is_viewing(chat.row.id) && core.window_focused() {
            return;
        }
        let now = util::now_ms();
        let replied_to_me = msg.reply_target != 0
            && msg
                .row
                .extra
                .get("reply_to_me")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        let important = msg.mentions_me || replied_to_me;
        if chat.is_muted(now) && !important {
            return;
        }
        if chat.row.chat_type == "groupchat" {
            let pol = self.group_policy(chat);
            if pol == "none" || (pol == "mentions" && !important) {
                return;
            }
        } else if chat.row.notify == "none" {
            return;
        }
        if self.quiet_now() {
            return;
        }

        let count = {
            let mut guard = self.pending.write().unwrap();
            let entry = guard.entry(chat.row.id).or_insert(0);
            *entry += 1;
            *entry
        };
        let notif = self.build(chat, msg, count, important);
        core.emit(CoreEvent::NotificationShown(notif.clone()));

        if core.settings.get_bool("notify.desktop") {
            let notif_clone = notif;
            let weak = self.core.clone();
            core.spawn(async move {
                if let Some(c) = weak.upgrade() {
                    let _ = c.notifier.send_dbus(&notif_clone).await;
                }
            });
        }
    }

    pub fn build(
        &self,
        chat: &ChatRuntime,
        msg: &MessageView,
        count: usize,
        important: bool,
    ) -> Notification {
        let Some(core) = self.core() else {
            return Notification {
                id: format!("chat-{}", chat.row.id),
                chat_id: chat.row.id,
                account_id: chat.row.account_id,
                title: chat.row.name.clone(),
                body: msg.row.body.clone(),
                icon: chat.avatar.clone(),
                sound: String::new(),
                priority: "normal".to_string(),
                is_request: chat.row.is_request,
            };
        };

        let content = core.settings.get_str("notify.content");
        let chat_name = if chat.row.name.is_empty() {
            util::localpart(&chat.row.jid).to_string()
        } else {
            chat.row.name.clone()
        };

        let mut title = if content == "nothing" {
            "Ward".to_string()
        } else if chat.row.chat_type == "groupchat" {
            let sname = if msg.sender_name.is_empty() {
                &msg.row.sender
            } else {
                &msg.sender_name
            };
            format!("{sname} — {chat_name}")
        } else {
            chat_name.clone()
        };

        if chat.row.is_request {
            title = if content == "nothing" {
                "Message request".to_string()
            } else {
                format!("Message request from {chat_name}")
            };
        }

        let body = if content == "nothing" {
            "New message".to_string()
        } else if content == "sender" {
            if count == 1 {
                "New message".to_string()
            } else {
                format!("{count} new messages")
            }
        } else if !msg.row.encryption.is_empty()
            && core.settings.get_bool("notify.hide_encrypted")
        {
            if count == 1 {
                "New encrypted message".to_string()
            } else {
                format!("{count} new encrypted messages")
            }
        } else if msg.row.body.is_empty() && !msg.attachments.is_empty() {
            let fname = &msg.attachments[0].name;
            format!("📎 {}", if fname.is_empty() { "File" } else { fname })
        } else {
            let text = if msg.row.kind == "me" && msg.row.body.len() >= 4 {
                &msg.row.body[4..]
            } else {
                &msg.row.body
            };
            let mut preview = markup_preview_text(
                text,
                msg.row.is_markdown,
                200,
                None,
                core.settings.get_bool("chats.markdown_others"),
            );
            if preview.is_empty() {
                preview = util::first_line(text, 200);
            }
            if msg.row.kind == "me" {
                preview = format!("* {} {preview}", msg.sender_name);
            }
            if count > 1 {
                preview = format!("{preview} (+{})", count - 1);
            }
            preview
        };

        let sound = if core.settings.get_bool("notify.sounds") && self.allow_sound_at(Instant::now())
        {
            if chat.row.is_request {
                "notify.sound_request".to_string()
            } else if important {
                "notify.sound_mention".to_string()
            } else {
                "notify.sound_message".to_string()
            }
        } else {
            String::new()
        };

        Notification {
            id: format!("chat-{}", chat.row.id),
            chat_id: chat.row.id,
            account_id: chat.row.account_id,
            title,
            body,
            icon: chat.avatar.clone(),
            sound,
            priority: if important { "high" } else { "normal" }.to_string(),
            is_request: chat.row.is_request,
        }
    }

    pub fn chat_read(&self, chat_id: i64) {
        let had = self.pending.write().unwrap().remove(&chat_id).is_some();
        if had {
            let nid = format!("chat-{chat_id}");
            if let Some(core) = self.core() {
                core.emit(CoreEvent::NotificationWithdrawn(nid.clone()));
                let weak = self.core.clone();
                core.spawn(async move {
                    if let Some(c) = weak.upgrade() {
                        let _ = c.notifier.withdraw_dbus(&nid).await;
                    }
                });
            }
        }
    }

    pub fn remove_chat(&self, chat_id: i64) {
        self.pending.write().unwrap().remove(&chat_id);
    }

    /// Send a desktop notification via `org.freedesktop.Notifications.Notify`.
    pub async fn send_dbus(&self, notif: &Notification) -> crate::Result<u32> {
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| crate::CoreError::Other(format!("D-Bus session unavailable: {e}")))?;
        let proxy = zbus::Proxy::new(
            &conn,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        .map_err(|e| crate::CoreError::Other(format!("Notifications D-Bus unavailable: {e}")))?;

        let replaces_id = self
            .dbus_ids
            .read()
            .unwrap()
            .get(&notif.id)
            .copied()
            .unwrap_or(0);
        let actions: Vec<&str> = Vec::new();
        let mut hints: HashMap<&str, Variant<'_>> = HashMap::new();
        let urgency: u8 = if notif.priority == "high" { 2 } else { 1 };
        hints.insert("urgency", Variant::new(urgency));
        hints.insert("desktop-entry", Variant::new(crate::APP_ID));
        let icon = if notif.icon.is_empty() {
            crate::APP_ID
        } else {
            notif.icon.as_str()
        };

        let nid: u32 = proxy
            .call(
                "Notify",
                &(
                    crate::APP_NAME,
                    replaces_id,
                    icon,
                    notif.title.as_str(),
                    notif.body.as_str(),
                    actions,
                    hints,
                    -1i32,
                ),
            )
            .await
            .map_err(|e| {
                debug!("D-Bus Notify failed: {e}");
                crate::CoreError::Other(format!("D-Bus Notify failed: {e}"))
            })?;

        self.dbus_ids
            .write()
            .unwrap()
            .insert(notif.id.clone(), nid);
        Ok(nid)
    }

    pub async fn withdraw_dbus(&self, notif_id: &str) -> crate::Result<()> {
        let nid = self.dbus_ids.write().unwrap().remove(notif_id);
        let Some(id) = nid else {
            return Ok(());
        };
        let conn = zbus::Connection::session()
            .await
            .map_err(|e| crate::CoreError::Other(format!("D-Bus session unavailable: {e}")))?;
        let proxy = zbus::Proxy::new(
            &conn,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        .map_err(|e| crate::CoreError::Other(format!("Notifications D-Bus unavailable: {e}")))?;
        let _: () = proxy.call("CloseNotification", &(id,)).await.unwrap_or(());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WardPaths;

    #[test]
    fn sound_cooldown_throttles_bursts_and_respects_zero() {
        let tmp = std::env::temp_dir().join(format!(
            "ward-notify-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let paths =
            WardPaths::resolve_with(None, Some(tmp.clone()), &tmp, None, None, None, None, None);
        paths.ensure_all().unwrap();
        let core = Core::new_in_memory(paths).unwrap();

        assert_eq!(core.settings.get_i64("notify.sound_cooldown"), 2);
        let t0 = Instant::now();
        assert!(core.notifier.allow_sound_at(t0));
        assert!(!core.notifier.allow_sound_at(t0 + Duration::from_millis(500)));
        assert!(!core.notifier.allow_sound_at(t0 + Duration::from_millis(1999)));
        assert!(core.notifier.allow_sound_at(t0 + Duration::from_secs(2)));
        assert!(!core.notifier.allow_sound_at(t0 + Duration::from_millis(2500)));

        // Setting cooldown to 0 disables throttling
        core.settings
            .set("notify.sound_cooldown", serde_json::json!(0))
            .unwrap();
        assert!(core.notifier.allow_sound_at(t0 + Duration::from_millis(2600)));
        assert!(core.notifier.allow_sound_at(t0 + Duration::from_millis(2600)));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
