//! Matrix messaging: text/emote/notice, replies, edits (`m.replace`), reactions
//! (`m.annotation`), redactions, threads (`m.thread`), mentions (`m.mentions`),
//! voice notes (MSC3245), polls (MSC3381), typing, read receipts, and presence.
//!
//! Enforces the fail-closed encrypted-room invariant: plaintext `m.room.message`,
//! `m.reaction`, and poll events are rejected if `room_encrypted == true`.

use crate::html::markdown_to_matrix_html;
use crate::http::{MatrixHttp, encode_path_segment};
use crate::types::{
    MatrixEvent, MediaInfo, Mentions, PollAnswer, PollKind, PresenceState, VoiceAudioMetadata,
};
use crate::{MatrixError, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Deserialize)]
pub struct SendEventResponse {
    pub event_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThreadsResponse {
    pub chunk: Vec<MatrixEvent>,
    #[serde(default)]
    pub next_batch: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RelationsResponse {
    pub chunk: Vec<MatrixEvent>,
    #[serde(default)]
    pub next_batch: Option<String>,
    #[serde(default)]
    pub prev_batch: Option<String>,
}

pub fn new_txn_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Fail-closed guard: never emit plaintext room events in an encrypted room.
pub fn ensure_plaintext_allowed(room_encrypted: bool, event_type: &str) -> Result<()> {
    if room_encrypted && event_type != "m.room.encrypted" {
        return Err(MatrixError::EncryptedRoomFailClosed(format!(
            "refusing to send plaintext {event_type} into encrypted room"
        )));
    }
    Ok(())
}

/// Send an event to a room, enforcing fail-closed encryption if `room_encrypted` is true.
pub async fn send_room_event(
    http: &MatrixHttp,
    room_id: &str,
    event_type: &str,
    content: &Value,
    room_encrypted: bool,
    txn_id: Option<&str>,
) -> Result<String> {
    ensure_plaintext_allowed(room_encrypted, event_type)?;
    let txn = txn_id.map(ToOwned::to_owned).unwrap_or_else(new_txn_id);
    let path = format!(
        "/_matrix/client/v3/rooms/{}/send/{}/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_type),
        encode_path_segment(&txn),
    );
    let resp: SendEventResponse = http.put_json(&path, content).await?;
    Ok(resp.event_id)
}

/// Validate a Matrix event ID (`$...`, no whitespace/control chars).
pub fn validate_event_id(event_id: &str) -> Result<()> {
    let trimmed = event_id.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('$')
        || trimmed.len() < 2
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(MatrixError::InvalidIdentifier(format!(
            "invalid Matrix event_id: {event_id:?}"
        )));
    }
    Ok(())
}

/// Normalize `msgtype` and `/me ` emote prefix so both GTK and Android emit spec-compliant `m.emote`.
pub fn normalize_msgtype_and_body<'a>(body: &'a str, msgtype: &'a str) -> (&'a str, &'a str) {
    let effective_type = if msgtype.trim().is_empty() {
        "m.text"
    } else {
        msgtype.trim()
    };
    if effective_type == "m.text"
        && let Some(rest) = body.strip_prefix("/me ")
        && !rest.trim().is_empty()
    {
        return ("m.emote", rest.trim_start());
    }
    (effective_type, body)
}

pub fn build_text_content(body: &str, msgtype: &str, mentions: Option<&Mentions>) -> Value {
    build_text_content_with_html(body, msgtype, None, mentions)
}

pub fn build_text_content_with_html(
    body: &str,
    msgtype: &str,
    custom_html: Option<&str>,
    mentions: Option<&Mentions>,
) -> Value {
    let (eff_type, eff_body) = normalize_msgtype_and_body(body, msgtype);
    let mut content = json!({
        "msgtype": eff_type,
        "body": eff_body,
    });
    let html_owned = match custom_html.map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => Some(h.to_string()),
        None => markdown_to_matrix_html(eff_body),
    };
    if let Some(ref html) = html_owned {
        content["format"] = json!("org.matrix.custom.html");
        content["formatted_body"] = json!(html);
    }
    if let Some(m) = mentions
        && (!m.user_ids.is_empty() || m.room)
    {
        content["m.mentions"] = serde_json::to_value(m).unwrap_or(Value::Null);
    }
    content
}

pub fn build_reply_content(
    body: &str,
    reply_to_event_id: &str,
    mentions: Option<&Mentions>,
) -> Value {
    build_reply_content_with_options(body, "m.text", None, reply_to_event_id, mentions)
}

pub fn build_reply_content_with_options(
    body: &str,
    msgtype: &str,
    custom_html: Option<&str>,
    reply_to_event_id: &str,
    mentions: Option<&Mentions>,
) -> Value {
    debug_assert!(
        reply_to_event_id.starts_with('$'),
        "reply_to_event_id must be a Matrix event ID starting with '$', got: {reply_to_event_id:?}"
    );
    let mut content = build_text_content_with_html(body, msgtype, custom_html, mentions);
    content["m.relates_to"] = json!({
        "m.in_reply_to": {
            "event_id": reply_to_event_id.trim()
        }
    });
    content
}

pub fn build_edit_content(new_body: &str, target_event_id: &str) -> Value {
    build_edit_content_with_options(new_body, "m.text", None, target_event_id, None)
}

pub fn build_edit_content_with_options(
    new_body: &str,
    msgtype: &str,
    new_html_body: Option<&str>,
    target_event_id: &str,
    mentions: Option<&Mentions>,
) -> Value {
    debug_assert!(
        target_event_id.starts_with('$'),
        "target_event_id must be a Matrix event ID starting with '$', got: {target_event_id:?}"
    );
    let (eff_type, eff_body) = normalize_msgtype_and_body(new_body, msgtype);
    let new_content = build_text_content_with_html(eff_body, eff_type, new_html_body, mentions);
    let mut outer = json!({
        "msgtype": eff_type,
        "body": format!("* {eff_body}"),
        "m.new_content": new_content,
        "m.mentions": {},
        "m.relates_to": {
            "rel_type": "m.replace",
            "event_id": target_event_id.trim(),
        }
    });
    if let Some(html) = outer["m.new_content"]["formatted_body"]
        .as_str()
        .map(ToOwned::to_owned)
    {
        outer["format"] = json!("org.matrix.custom.html");
        outer["formatted_body"] = json!(format!("* {html}"));
    }
    outer
}

pub fn build_reaction_content(target_event_id: &str, key: &str) -> Value {
    debug_assert!(
        target_event_id.starts_with('$'),
        "target_event_id must be a Matrix event ID starting with '$', got: {target_event_id:?}"
    );
    json!({
        "m.relates_to": {
            "rel_type": "m.annotation",
            "event_id": target_event_id.trim(),
            "key": key,
        }
    })
}

pub fn build_thread_reply_content(
    body: &str,
    thread_root_id: &str,
    reply_to_event_id: Option<&str>,
    mentions: Option<&Mentions>,
) -> Value {
    build_thread_reply_content_with_options(
        body,
        "m.text",
        None,
        thread_root_id,
        reply_to_event_id,
        mentions,
    )
}

pub fn build_thread_reply_content_with_options(
    body: &str,
    msgtype: &str,
    custom_html: Option<&str>,
    thread_root_id: &str,
    reply_to_event_id: Option<&str>,
    mentions: Option<&Mentions>,
) -> Value {
    debug_assert!(
        thread_root_id.starts_with('$'),
        "thread_root_id must be a Matrix event ID starting with '$', got: {thread_root_id:?}"
    );
    let mut content = build_text_content_with_html(body, msgtype, custom_html, mentions);
    let clean_reply = reply_to_event_id
        .map(str::trim)
        .filter(|s| s.starts_with('$'));
    let fallback_reply = clean_reply.unwrap_or_else(|| thread_root_id.trim());
    content["m.relates_to"] = json!({
        "rel_type": "m.thread",
        "event_id": thread_root_id.trim(),
        "is_falling_back": clean_reply.is_none(),
        "m.in_reply_to": {
            "event_id": fallback_reply
        }
    });
    content
}

/// Build a spec-compliant media message (`m.image`, `m.video`, `m.audio`, `m.file`).
/// Enforces mutual exclusion between unencrypted `url` and encrypted `file`, and
/// properly formats MSC2530 captions (`body` = caption, `filename` = original filename).
#[allow(clippy::too_many_arguments)]
pub fn build_media_content(
    msgtype: &str,
    filename: &str,
    caption: &str,
    mimetype: &str,
    size: u64,
    mxc_url: Option<&str>,
    encrypted_file: Option<&Value>,
    is_voice: bool,
) -> Value {
    let clean_filename = filename.trim();
    let clean_caption = caption.trim();
    let body = if !clean_caption.is_empty() {
        clean_caption
    } else if !clean_filename.is_empty() {
        clean_filename
    } else {
        "attachment"
    };
    let mime = if mimetype.trim().is_empty() {
        "application/octet-stream"
    } else {
        mimetype.trim()
    };
    let mut content = json!({
        "msgtype": msgtype,
        "body": body,
        "info": {
            "mimetype": mime,
            "size": size,
        }
    });
    if !clean_filename.is_empty() && (!clean_caption.is_empty() || msgtype == "m.file") {
        content["filename"] = json!(clean_filename);
    }
    if !clean_caption.is_empty()
        && let Some(html) = markdown_to_matrix_html(clean_caption)
    {
        content["format"] = json!("org.matrix.custom.html");
        content["formatted_body"] = json!(html);
    }
    if is_voice && msgtype == "m.audio" {
        content["org.matrix.msc3245.voice"] = json!({});
        content["org.matrix.msc1767.audio"] = json!({});
    }
    if let Some(file) = encrypted_file {
        content["file"] = file.clone();
    } else if let Some(url) = mxc_url {
        content["url"] = json!(url);
    }
    content
}

/// Build an MSC3245 / MSC1767 voice note `m.audio` event content.
pub fn build_voice_note_content(
    body: &str,
    mxc_url: Option<&str>,
    encrypted_file: Option<&Value>,
    mimetype: &str,
    size: u64,
    audio_meta: &VoiceAudioMetadata,
) -> Value {
    let mut content = json!({
        "msgtype": "m.audio",
        "body": body,
        "info": {
            "mimetype": mimetype,
            "size": size,
            "duration": audio_meta.duration,
        },
        "org.matrix.msc3245.voice": {},
        "org.matrix.msc1767.audio": {
            "duration": audio_meta.duration,
            "waveform": audio_meta.waveform,
        }
    });
    if let Some(file) = encrypted_file {
        content["file"] = file.clone();
    } else if let Some(url) = mxc_url {
        content["url"] = json!(url);
    }
    content
}

/// Build an MSC3381 poll start (`org.matrix.msc3381.poll.start` / `m.poll.start`).
pub fn build_poll_start_content(
    question: &str,
    answers: &[PollAnswer],
    kind: PollKind,
    max_selections: u32,
) -> Value {
    let fallback_answers: Vec<String> = answers
        .iter()
        .enumerate()
        .map(|(i, a)| format!("{}. {}", i + 1, a.text))
        .collect();
    let fallback_text = format!("{question}\n{}", fallback_answers.join("\n"));
    let answer_objs: Vec<Value> = answers
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "m.text": a.text,
                "org.matrix.msc1767.text": a.text,
            })
        })
        .collect();

    json!({
        "org.matrix.msc3381.poll.start": {
            "question": { "org.matrix.msc1767.text": question, "m.text": question },
            "kind": kind,
            "max_selections": max_selections,
            "answers": answer_objs,
        },
        "org.matrix.msc1767.text": fallback_text,
    })
}

pub fn build_poll_response_content(poll_event_id: &str, answer_ids: &[String]) -> Value {
    json!({
        "org.matrix.msc3381.poll.response": {
            "answers": answer_ids,
        },
        "m.relates_to": {
            "rel_type": "m.reference",
            "event_id": poll_event_id,
        }
    })
}

pub fn build_poll_end_content(poll_event_id: &str, text: &str) -> Value {
    json!({
        "org.matrix.msc3381.poll.end": {},
        "org.matrix.msc1767.text": text,
        "m.relates_to": {
            "rel_type": "m.reference",
            "event_id": poll_event_id,
        }
    })
}

pub async fn redact_event(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
    reason: Option<&str>,
) -> Result<String> {
    let txn = new_txn_id();
    let path = format!(
        "/_matrix/client/v3/rooms/{}/redact/{}/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_id),
        encode_path_segment(&txn),
    );
    let body = match reason {
        Some(r) => json!({ "reason": r }),
        None => json!({}),
    };
    let resp: SendEventResponse = http.put_json(&path, &body).await?;
    Ok(resp.event_id)
}

pub async fn send_typing(
    http: &MatrixHttp,
    room_id: &str,
    user_id: &str,
    typing: bool,
    timeout_ms: u64,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/typing/{}",
        encode_path_segment(room_id),
        encode_path_segment(user_id),
    );
    let body = if typing {
        json!({ "typing": true, "timeout": timeout_ms })
    } else {
        json!({ "typing": false })
    };
    let _: Value = http.put_json(&path, &body).await?;
    Ok(())
}

pub async fn send_read_receipt(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
    receipt_type: &str, // "m.read" or "m.read.private"
    thread_id: Option<&str>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/receipt/{}/{}",
        encode_path_segment(room_id),
        encode_path_segment(receipt_type),
        encode_path_segment(event_id),
    );
    let body = match thread_id {
        Some(tid) => json!({ "thread_id": tid }),
        None => json!({}),
    };
    let _: Value = http.post_json(&path, &body).await?;
    Ok(())
}

pub async fn set_fully_read_marker(
    http: &MatrixHttp,
    room_id: &str,
    fully_read_event_id: &str,
    read_receipt_event_id: Option<&str>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/read_markers",
        encode_path_segment(room_id)
    );
    let mut body = json!({ "m.fully_read": fully_read_event_id });
    if let Some(rr) = read_receipt_event_id {
        body["m.read"] = json!(rr);
    }
    let _: Value = http.post_json(&path, &body).await?;
    Ok(())
}

pub async fn set_presence(
    http: &MatrixHttp,
    user_id: &str,
    presence: PresenceState,
    status_msg: Option<&str>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/presence/{}/status",
        encode_path_segment(user_id)
    );
    let mut body = json!({ "presence": presence });
    if let Some(msg) = status_msg {
        body["status_msg"] = json!(msg);
    }
    let _: Value = http.put_json(&path, &body).await?;
    Ok(())
}

pub async fn get_threads(
    http: &MatrixHttp,
    room_id: &str,
    from: Option<&str>,
    limit: u32,
) -> Result<ThreadsResponse> {
    let mut path = format!(
        "/_matrix/client/v1/rooms/{}/threads?limit={limit}",
        encode_path_segment(room_id)
    );
    if let Some(f) = from {
        path.push_str(&format!("&from={}", encode_path_segment(f)));
    }
    http.get_json(&path).await
}

pub async fn get_relations(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
    rel_type: Option<&str>,
    from: Option<&str>,
    limit: u32,
) -> Result<RelationsResponse> {
    let mut path = format!(
        "/_matrix/client/v1/rooms/{}/relations/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_id),
    );
    if let Some(rt) = rel_type {
        path.push_str(&format!("/{}", encode_path_segment(rt)));
    }
    path.push_str(&format!("?limit={limit}"));
    if let Some(f) = from {
        path.push_str(&format!("&from={}", encode_path_segment(f)));
    }
    http.get_json(&path).await
}

pub async fn get_edit_history(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
    from: Option<&str>,
    limit: u32,
) -> Result<RelationsResponse> {
    get_relations(http, room_id, event_id, Some("m.replace"), from, limit).await
}

/// Build an MSC3488 `m.location` message content with `geo:lat,lon` URI.
pub fn build_location_content(
    body: &str,
    lat: f64,
    lon: f64,
    uncertainty: Option<f64>,
    description: Option<&str>,
    ts: Option<u64>,
) -> Value {
    let geo_uri = match uncertainty {
        Some(u) => format!("geo:{lat},{lon};u={u}"),
        None => format!("geo:{lat},{lon}"),
    };
    let mut loc = json!({ "uri": geo_uri });
    if let Some(desc) = description {
        loc["description"] = json!(desc);
    }
    let mut content = json!({
        "msgtype": "m.location",
        "body": body,
        "geo_uri": geo_uri,
        "org.matrix.msc3488.location": loc,
        "org.matrix.msc1767.text": body,
    });
    if let Some(t) = ts {
        content["org.matrix.msc3488.ts"] = json!(t);
    }
    content
}

/// Build an `m.sticker` event content.
pub fn build_sticker_content(
    body: &str,
    mxc_url: Option<&str>,
    encrypted_file: Option<&Value>,
    info: &MediaInfo,
) -> Value {
    let mut content = json!({
        "body": body,
        "info": info,
    });
    if let Some(file) = encrypted_file {
        content["file"] = file.clone();
    } else if let Some(url) = mxc_url {
        content["url"] = json!(url);
    }
    content
}

/// Canonical MSC3381 poll specification parsed from `m.poll.start` / `org.matrix.msc3381.poll.start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollSpec {
    pub poll_event_id: String,
    pub question: String,
    pub kind: PollKind,
    pub max_selections: u32,
    pub answers: Vec<PollAnswer>,
}

impl PollSpec {
    pub fn from_event(event: &MatrixEvent) -> Option<Self> {
        let start = event
            .content
            .get("org.matrix.msc3381.poll.start")
            .or_else(|| event.content.get("m.poll.start"))?;
        let poll_event_id = event.event_id.clone()?;
        let question = start
            .get("question")
            .and_then(|q| {
                q.get("m.text")
                    .or_else(|| q.get("org.matrix.msc1767.text"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or_default()
            .to_string();
        let kind = match start.get("kind").and_then(|v| v.as_str()) {
            Some("m.undisclosed") | Some("org.matrix.msc3381.poll.undisclosed") => {
                PollKind::Undisclosed
            }
            _ => PollKind::Disclosed,
        };
        let max_selections = start
            .get("max_selections")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .max(1) as u32;
        let answers = start
            .get("answers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let id = a.get("id")?.as_str()?.to_string();
                        let text = a
                            .get("m.text")
                            .or_else(|| a.get("org.matrix.msc1767.text"))
                            .and_then(|t| t.as_str())
                            .unwrap_or_default()
                            .to_string();
                        Some(PollAnswer { id, text })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Some(Self {
            poll_event_id,
            question,
            kind,
            max_selections,
            answers,
        })
    }
}

/// Canonical MSC3381 poll tally: keeps latest vote per sender, enforces `max_selections`,
/// respects `m.poll.end`, and supports disclosed/undisclosed visibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollTally {
    pub poll_event_id: String,
    pub kind: PollKind,
    pub closed: bool,
    pub closed_ts: Option<u64>,
    pub total_voters: usize,
    pub counts: BTreeMap<String, usize>,
    pub voter_selections: BTreeMap<String, Vec<String>>,
}

impl PollTally {
    pub fn tally(spec: &PollSpec, events: &[MatrixEvent]) -> Self {
        let valid_ids: BTreeSet<&str> = spec.answers.iter().map(|a| a.id.as_str()).collect();
        let mut closed = false;
        let mut closed_ts: Option<u64> = None;

        for ev in events {
            let relates_to_poll = ev
                .content
                .get("m.relates_to")
                .and_then(|r| r.get("event_id"))
                .and_then(|v| v.as_str())
                == Some(spec.poll_event_id.as_str());
            if !relates_to_poll {
                continue;
            }
            if ev.event_type == "m.poll.end"
                || ev.event_type == "org.matrix.msc3381.poll.end"
                || ev.content.get("m.poll.end").is_some()
                || ev.content.get("org.matrix.msc3381.poll.end").is_some()
            {
                closed = true;
                if let Some(ts) = ev.origin_server_ts {
                    closed_ts = Some(closed_ts.map_or(ts, |prev| prev.min(ts)));
                }
            }
        }

        // Track (ts, order_idx, selections) per sender so latest vote wins.
        let mut latest_votes: BTreeMap<String, (u64, usize, Vec<String>)> = BTreeMap::new();
        for (idx, ev) in events.iter().enumerate() {
            let relates_to_poll = ev
                .content
                .get("m.relates_to")
                .and_then(|r| r.get("event_id"))
                .and_then(|v| v.as_str())
                == Some(spec.poll_event_id.as_str());
            if !relates_to_poll {
                continue;
            }
            let Some(resp) = ev
                .content
                .get("org.matrix.msc3381.poll.response")
                .or_else(|| ev.content.get("m.poll.response"))
            else {
                continue;
            };
            let Some(sender) = ev.sender.as_ref() else {
                continue;
            };
            let ts = ev.origin_server_ts.unwrap_or(0);
            if let Some(end_ts) = closed_ts
                && ts > end_ts
            {
                continue;
            }

            let mut seen = BTreeSet::new();
            let mut selections = Vec::new();
            if let Some(arr) = resp.get("answers").and_then(|v| v.as_array()) {
                for ans in arr {
                    if selections.len() >= spec.max_selections as usize {
                        break;
                    }
                    if let Some(id) = ans.as_str()
                        && valid_ids.contains(id)
                        && seen.insert(id.to_string())
                    {
                        selections.push(id.to_string());
                    }
                }
            }

            let replace = match latest_votes.get(sender) {
                None => true,
                Some((prev_ts, prev_idx, _)) => (ts, idx) >= (*prev_ts, *prev_idx),
            };
            if replace {
                latest_votes.insert(sender.clone(), (ts, idx, selections));
            }
        }

        let mut counts: BTreeMap<String, usize> =
            spec.answers.iter().map(|a| (a.id.clone(), 0)).collect();
        let mut voter_selections = BTreeMap::new();
        for (sender, (_, _, sels)) in latest_votes {
            for id in &sels {
                if let Some(c) = counts.get_mut(id) {
                    *c += 1;
                }
            }
            voter_selections.insert(sender, sels);
        }

        let total_voters = voter_selections.len();
        Self {
            poll_event_id: spec.poll_event_id.clone(),
            kind: spec.kind,
            closed,
            closed_ts,
            total_voters,
            counts,
            voter_selections,
        }
    }

    /// Returns vote counts only if the poll is disclosed or already closed.
    pub fn visible_counts(&self) -> Option<&BTreeMap<String, usize>> {
        if self.kind == PollKind::Disclosed || self.closed {
            Some(&self.counts)
        } else {
            None
        }
    }
}
