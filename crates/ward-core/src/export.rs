//! Chat history export for both Matrix and XMPP rooms/DMs.
//!
//! Supports `Html`, `PlainText`, and `Json` output formats with optional
//! attachment copying into a sibling directory.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use ward_storage::db::Database;
use ward_storage::models::{AttachmentRow, ChatRow, MessageRow, Protocol};

use crate::models::{CoreError, Result};

/// Supported chat export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Html,
    PlainText,
    Json,
}

/// Options controlling `export_chat_history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub copy_attachments: bool,
    pub attachments_dir_name: String,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Html,
            copy_attachments: false,
            attachments_dir_name: "attachments".to_string(),
        }
    }
}

/// Summary returned after exporting a chat's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReport {
    pub output_path: PathBuf,
    pub message_count: usize,
    pub attachments_copied: usize,
}

/// Export all messages (and optionally attachments) for `chat_id` (Matrix or XMPP)
/// to `output_path`.
pub fn export_chat_history(
    db: &Database,
    chat_id: i64,
    output_path: &Path,
    options: &ExportOptions,
) -> Result<ExportReport> {
    let chat = db
        .get_chat(chat_id)?
        .ok_or(CoreError::ChatNotFound(chat_id))?;
    let protocol = db
        .get_account(chat.account_id)?
        .map(|a| a.protocol)
        .unwrap_or(Protocol::Xmpp);

    let messages = load_all_messages(db, chat_id)?;
    let msg_ids: Vec<i64> = messages.iter().map(|m| m.id).collect();
    let attachments_map = db.load_attachments_for_messages(&msg_ids)?;

    let mut copied_paths: HashMap<i64, String> = HashMap::new();
    let mut attachments_copied = 0usize;

    if options.copy_attachments {
        let base_dir = output_path.parent().unwrap_or_else(|| Path::new("."));
        let dir_name = if options.attachments_dir_name.is_empty() {
            "attachments"
        } else {
            &options.attachments_dir_name
        };
        let att_dir = base_dir.join(dir_name);
        for atts in attachments_map.values() {
            for att in atts {
                if att.local_path.is_empty() {
                    continue;
                }
                let src = Path::new(&att.local_path);
                if !src.is_file() {
                    continue;
                }
                std::fs::create_dir_all(&att_dir)
                    .map_err(|e| CoreError::Other(format!("create attachments dir: {e}")))?;
                let file_name = src
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.is_empty())
                    .unwrap_or("attachment.bin");
                let dest_name = format!("{}_{}", att.id, sanitize_filename(file_name));
                let dest = att_dir.join(&dest_name);
                std::fs::copy(src, &dest)
                    .map_err(|e| CoreError::Other(format!("copy attachment: {e}")))?;
                copied_paths.insert(att.id, format!("{dir_name}/{dest_name}"));
                attachments_copied += 1;
            }
        }
    }

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| CoreError::Other(format!("create export dir: {e}")))?;
    }

    let content = match options.format {
        ExportFormat::PlainText => {
            render_plain_text(&chat, protocol, &messages, &attachments_map, &copied_paths)
        }
        ExportFormat::Json => {
            render_json(&chat, protocol, &messages, &attachments_map, &copied_paths)?
        }
        ExportFormat::Html => {
            render_html(&chat, protocol, &messages, &attachments_map, &copied_paths)
        }
    };

    std::fs::write(output_path, content.as_bytes())
        .map_err(|e| CoreError::Other(format!("write export file: {e}")))?;

    Ok(ExportReport {
        output_path: output_path.to_path_buf(),
        message_count: messages.len(),
        attachments_copied,
    })
}

fn load_all_messages(db: &Database, chat_id: i64) -> Result<Vec<MessageRow>> {
    const PAGE_SIZE: usize = 500;
    let mut chunks: Vec<Vec<MessageRow>> = Vec::new();
    let mut before: Option<(i64, i64)> = None;
    loop {
        let page = db.load_messages_page(chat_id, before, PAGE_SIZE)?;
        if page.is_empty() {
            break;
        }
        let oldest = &page[0];
        before = Some((oldest.timestamp, oldest.id));
        let done = page.len() < PAGE_SIZE;
        chunks.push(page);
        if done {
            break;
        }
    }
    chunks.reverse();
    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for chunk in chunks {
        out.extend(chunk);
    }
    Ok(out)
}

fn format_timestamp_ms(ts_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ts_ms)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            _ => c,
        })
        .collect()
}

fn render_plain_text(
    chat: &ChatRow,
    protocol: Protocol,
    messages: &[MessageRow],
    attachments: &HashMap<i64, Vec<AttachmentRow>>,
    copied_paths: &HashMap<i64, String>,
) -> String {
    let mut out = String::new();
    let title = if chat.name.is_empty() {
        &chat.jid
    } else {
        &chat.name
    };
    let _ = writeln!(out, "Chat: {title} ({})", chat.jid);
    let _ = writeln!(out, "Protocol: {}", protocol.as_str());
    let _ = writeln!(out, "Type: {}", chat.chat_type);
    let _ = writeln!(out, "Exported: {}", Utc::now().format("%Y-%m-%d %H:%M:%S UTC"));
    let _ = writeln!(out, "Messages: {}", messages.len());
    let _ = writeln!(out, "{}", "-".repeat(60));

    for msg in messages {
        let sender = if msg.sender.is_empty() {
            &msg.sender_jid
        } else {
            &msg.sender
        };
        let ts = format_timestamp_ms(msg.timestamp);
        if msg.retracted != 0 {
            let _ = writeln!(out, "[{ts}] {sender}: [retracted]");
        } else {
            let _ = writeln!(out, "[{ts}] {sender}: {}", msg.body);
        }
        if let Some(atts) = attachments.get(&msg.id) {
            for att in atts {
                let label = if att.name.is_empty() {
                    "attachment"
                } else {
                    &att.name
                };
                if let Some(rel) = copied_paths.get(&att.id) {
                    let _ = writeln!(out, "  [attachment: {label} -> {rel}]");
                } else {
                    let _ = writeln!(out, "  [attachment: {label}]");
                }
            }
        }
    }
    out
}

fn render_json(
    chat: &ChatRow,
    protocol: Protocol,
    messages: &[MessageRow],
    attachments: &HashMap<i64, Vec<AttachmentRow>>,
    copied_paths: &HashMap<i64, String>,
) -> Result<String> {
    let msg_json: Vec<serde_json::Value> = messages
        .iter()
        .map(|msg| {
            let atts: Vec<serde_json::Value> = attachments
                .get(&msg.id)
                .map(|list| {
                    list.iter()
                        .map(|att| {
                            json!({
                                "id": att.id,
                                "name": att.name,
                                "mime": att.mime,
                                "size": att.size,
                                "url": att.url,
                                "local_path": att.local_path,
                                "exported_path": copied_paths.get(&att.id),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "id": msg.id,
                "stanza_id": msg.stanza_id,
                "sender": msg.sender,
                "sender_jid": msg.sender_jid,
                "direction": msg.direction,
                "timestamp": msg.timestamp,
                "timestamp_utc": format_timestamp_ms(msg.timestamp),
                "body": if msg.retracted != 0 { "" } else { &msg.body },
                "retracted": msg.retracted != 0,
                "edited": msg.edited,
                "reply_to": msg.reply_to,
                "thread_root_id": msg.thread_root_id,
                "attachments": atts,
            })
        })
        .collect();

    let payload = json!({
        "chat": {
            "id": chat.id,
            "jid": chat.jid,
            "name": chat.name,
            "chat_type": chat.chat_type,
            "protocol": protocol.as_str(),
        },
        "exported_at": Utc::now().to_rfc3339(),
        "message_count": messages.len(),
        "messages": msg_json,
    });
    serde_json::to_string_pretty(&payload)
        .map_err(|e| CoreError::Other(format!("serialize export json: {e}")))
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_html(
    chat: &ChatRow,
    protocol: Protocol,
    messages: &[MessageRow],
    attachments: &HashMap<i64, Vec<AttachmentRow>>,
    copied_paths: &HashMap<i64, String>,
) -> String {
    let title = if chat.name.is_empty() {
        &chat.jid
    } else {
        &chat.name
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
         <style>body{{font-family:system-ui,sans-serif;max-width:860px;margin:2rem auto;padding:0 1rem;color:#1e1e1e;background:#fafafa;}}\
         header{{border-bottom:1px solid #ddd;padding-bottom:1rem;margin-bottom:1.5rem;}}\
         .meta{{color:#666;font-size:0.9rem;}}\
         .msg{{padding:0.65rem 0.9rem;margin:0.5rem 0;border-radius:8px;background:#fff;border:1px solid #e6e6e6;}}\
         .msg.out{{background:#eef6ff;border-color:#cfe3ff;}}\
         .msg-head{{font-size:0.85rem;color:#555;margin-bottom:0.25rem;}}\
         .sender{{font-weight:600;color:#222;}}\
         .body{{white-space:pre-wrap;word-break:break-word;}}\
         .att{{margin-top:0.35rem;font-size:0.85rem;}}</style>\n</head>\n<body>",
        html_escape(title)
    );
    let _ = writeln!(
        out,
        "<header><h1>{}</h1><div class=\"meta\">{} &middot; {} &middot; {} messages &middot; Exported {}</div></header>",
        html_escape(title),
        html_escape(&chat.jid),
        html_escape(protocol.as_str()),
        messages.len(),
        html_escape(&Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string()),
    );

    for msg in messages {
        let cls = if msg.direction == 1 { "msg out" } else { "msg" };
        let sender = if msg.sender.is_empty() {
            &msg.sender_jid
        } else {
            &msg.sender
        };
        let ts = format_timestamp_ms(msg.timestamp);
        let body_html = if msg.retracted != 0 {
            "<em>[retracted]</em>".to_string()
        } else {
            html_escape(&msg.body)
        };
        let _ = writeln!(
            out,
            "<div class=\"{cls}\"><div class=\"msg-head\"><span class=\"sender\">{}</span> &middot; <span>{}</span></div><div class=\"body\">{body_html}</div>",
            html_escape(sender),
            html_escape(&ts),
        );
        if let Some(atts) = attachments.get(&msg.id) {
            for att in atts {
                let label = if att.name.is_empty() {
                    "attachment"
                } else {
                    &att.name
                };
                if let Some(rel) = copied_paths.get(&att.id) {
                    let _ = writeln!(
                        out,
                        "<div class=\"att\">Attachment: <a href=\"{}\">{}</a></div>",
                        html_escape(rel),
                        html_escape(label)
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "<div class=\"att\">Attachment: {}</div>",
                        html_escape(label)
                    );
                }
            }
        }
        let _ = writeln!(out, "</div>");
    }

    let _ = writeln!(out, "</body>\n</html>");
    out
}
