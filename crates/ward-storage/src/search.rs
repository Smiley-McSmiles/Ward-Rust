//! FTS5 full-text search query parser and SQL builder (mirrors `ward/core/search.py`).

use std::collections::BTreeSet;

use chrono::{Local, NaiveDate, NaiveTime, TimeZone};
use rusqlite::types::Value as SqlValue;

pub const HAS_VALUES: &[&str] = &["file", "link", "image", "reaction"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub words: Vec<String>,
    pub phrases: Vec<String>,
    pub from: Vec<String>,
    pub in_chat: Vec<String>,
    pub has: BTreeSet<String>,
    pub before: Option<NaiveDate>,
    pub after: Option<NaiveDate>,
    pub errors: Vec<String>,
}

impl SearchQuery {
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
            && self.phrases.is_empty()
            && self.from.is_empty()
            && self.in_chat.is_empty()
            && self.has.is_empty()
            && self.before.is_none()
            && self.after.is_none()
    }
}

/// Tokenize shell-like search text supporting `"quoted phrases"`, falling back cleanly on unclosed quotes.
fn tokenize(input: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut was_quoted = false;
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                in_quotes = false;
            } else if c == '\\' {
                if let Some(&next) = chars.peek()
                    && (next == '"' || next == '\\')
                {
                    cur.push(next);
                    chars.next();
                    continue;
                }
                cur.push(c);
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
            was_quoted = true;
            in_token = true;
        } else if c.is_whitespace() {
            if in_token {
                out.push((std::mem::take(&mut cur), was_quoted));
                was_quoted = false;
                in_token = false;
            }
        } else if c == '\\' {
            in_token = true;
            if let Some(next) = chars.next() {
                cur.push(next);
            }
        } else {
            in_token = true;
            cur.push(c);
        }
    }
    if in_quotes {
        // Unclosed quote while typing: fall back to whitespace split without quotes.
        return input
            .replace('"', " ")
            .split_whitespace()
            .map(|t| (t.to_string(), false))
            .collect();
    }
    if in_token {
        out.push((cur, was_quoted));
    }
    out
}

pub fn parse_search_query(text: &str) -> SearchQuery {
    let mut q = SearchQuery::default();
    for (tok, was_quoted) in tokenize(text) {
        if !was_quoted && let Some((raw_key, val)) = tok.split_once(':') {
            let key = raw_key.to_ascii_lowercase();
            if !val.is_empty() && matches!(key.as_str(), "from" | "in" | "has" | "before" | "after") {
                match key.as_str() {
                    "from" => q.from.push(val.to_string()),
                    "in" => q.in_chat.push(val.to_string()),
                    "has" => {
                        let low = val.to_ascii_lowercase();
                        if HAS_VALUES.contains(&low.as_str()) {
                            q.has.insert(low);
                        } else {
                            q.errors.push(tok);
                        }
                    }
                    "before" => match NaiveDate::parse_from_str(val, "%Y-%m-%d") {
                        Ok(d) => q.before = Some(d),
                        Err(_) => q.errors.push(tok),
                    },
                    "after" => match NaiveDate::parse_from_str(val, "%Y-%m-%d") {
                        Ok(d) => q.after = Some(d),
                        Err(_) => q.errors.push(tok),
                    },
                    _ => {}
                }
                continue;
            }
        }
        if was_quoted && tok.contains(' ') {
            q.phrases.push(tok);
        } else if !tok.is_empty() {
            q.words.push(tok);
        }
    }
    q
}

fn fts_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Build a safe FTS5 `MATCH` expression (all tokens double-quoted; optional `*` prefix on last word).
pub fn fts_expression(q: &SearchQuery, prefix_last: bool) -> Option<String> {
    let words: Vec<&String> = q
        .words
        .iter()
        .filter(|w| w.chars().any(|c| c.is_alphanumeric() || c == '_'))
        .collect();
    let mut parts = Vec::with_capacity(words.len() + q.phrases.len());
    for (i, w) in words.iter().enumerate() {
        let mut tok = fts_quote(w);
        if prefix_last && i + 1 == words.len() {
            tok.push('*');
        }
        parts.push(tok);
    }
    for p in &q.phrases {
        parts.push(fts_quote(p));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" AND "))
    }
}

fn date_ms(d: NaiveDate, end_of_day: bool) -> i64 {
    let time = if end_of_day {
        NaiveTime::from_hms_milli_opt(23, 59, 59, 999).expect("valid time")
    } else {
        NaiveTime::from_hms_opt(0, 0, 0).expect("valid time")
    };
    let naive = d.and_time(time);
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|| naive.and_utc().timestamp_millis())
}

pub fn build_search_sql(
    q: &SearchQuery,
    chat_id: Option<i64>,
    limit: usize,
) -> (String, Vec<SqlValue>) {
    let expr = fts_expression(q, true);
    let mut params: Vec<SqlValue> = Vec::new();
    let mut sql = Vec::new();

    if let Some(expr) = expr {
        sql.push(
            "SELECT m.id, m.chat_id, m.sender, m.direction, m.timestamp, m.body, m.is_markdown, \
             snippet(messages_fts, 0, char(2), char(3), '…', 16) AS snippet, c.name AS chat_name, \
             c.jid AS chat_jid, c.type AS chat_type, c.account_id \
             FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid JOIN chats c ON c.id = m.chat_id \
             WHERE messages_fts MATCH ?"
                .to_string(),
        );
        params.push(SqlValue::Text(expr));
    } else {
        sql.push(
            "SELECT m.id, m.chat_id, m.sender, m.direction, m.timestamp, m.body, m.is_markdown, \
             substr(m.body, 1, 120) AS snippet, c.name AS chat_name, c.jid AS chat_jid, c.type AS chat_type, \
             c.account_id FROM messages m JOIN chats c ON c.id = m.chat_id WHERE 1"
                .to_string(),
        );
    }

    sql.push("AND m.retracted = 0".to_string());

    if let Some(cid) = chat_id {
        sql.push("AND m.chat_id = ?".to_string());
        params.push(SqlValue::Integer(cid));
    }

    for who in &q.from {
        if who.eq_ignore_ascii_case("me") || who.eq_ignore_ascii_case("myself") {
            sql.push("AND m.direction = 1".to_string());
            continue;
        }
        let cleaned = who.replace(['%', '_'], "");
        let like = format!("%{cleaned}%");
        sql.push(
            "AND (m.sender LIKE ? OR m.sender_jid LIKE ? OR EXISTS (\
             SELECT 1 FROM contacts ct WHERE ct.account_id = c.account_id AND ct.jid = m.sender \
             AND (ct.name LIKE ? OR ct.nickname LIKE ? OR ct.pep_nick LIKE ?)))"
                .to_string(),
        );
        for _ in 0..5 {
            params.push(SqlValue::Text(like.clone()));
        }
    }

    for loc in &q.in_chat {
        let cleaned = loc.replace(['%', '_'], "");
        let like = format!("%{cleaned}%");
        sql.push("AND (c.name LIKE ? OR c.jid LIKE ?)".to_string());
        params.push(SqlValue::Text(like.clone()));
        params.push(SqlValue::Text(like));
    }

    if q.has.contains("file") || q.has.contains("image") {
        let mut cond = String::from("AND EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = m.id");
        if q.has.contains("image") {
            cond.push_str(" AND a.mime LIKE 'image/%'");
        }
        cond.push(')');
        sql.push(cond);
    }

    if q.has.contains("link") {
        sql.push(
            "AND (m.body LIKE '%http://%' OR m.body LIKE '%https://%' OR m.body LIKE '%xmpp:%' OR m.body LIKE '%matrix:%')"
                .to_string(),
        );
    }

    if q.has.contains("reaction") {
        sql.push("AND EXISTS (SELECT 1 FROM reactions r WHERE r.message_id = m.id)".to_string());
    }

    if let Some(before) = q.before {
        sql.push("AND m.timestamp < ?".to_string());
        params.push(SqlValue::Integer(date_ms(before, false)));
    }

    if let Some(after) = q.after {
        sql.push("AND m.timestamp > ?".to_string());
        params.push(SqlValue::Integer(date_ms(after, true)));
    }

    sql.push("ORDER BY m.timestamp DESC, m.id DESC LIMIT ?".to_string());
    params.push(SqlValue::Integer(limit as i64));

    (sql.join(" "), params)
}
