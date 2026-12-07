//! Display name resolution across accounts, contacts, chats, and MUC occupants
//! (mirrors `ward/core/names.py`).

use crate::models::{AccountRow, ChatRow, ContactRow, MessageRow, OccupantRow};
use crate::util::{bare_jid, localpart, resource_part};

/// Best display name for a contact row (`nickname -> name (roster) -> pep_nick -> localpart -> jid`).
pub fn contact_display_name(contact: &ContactRow) -> &str {
    if !contact.nickname.is_empty() {
        return &contact.nickname;
    }
    if !contact.name.is_empty() {
        return &contact.name;
    }
    if !contact.pep_nick.is_empty() {
        return &contact.pep_nick;
    }
    let lp = localpart(&contact.jid);
    if !lp.is_empty() { lp } else { &contact.jid }
}

/// Display name for a JID in the context of an account and optional contact row.
pub fn jid_display_name(account: Option<&AccountRow>, contact: Option<&ContactRow>, jid: &str) -> String {
    if let Some(acc) = account
        && bare_jid(jid) == bare_jid(&acc.jid)
    {
        return "Note to self".to_string();
    }
    if let Some(c) = contact {
        return contact_display_name(c).to_string();
    }
    let lp = localpart(jid);
    if !lp.is_empty() {
        lp.to_string()
    } else {
        jid.to_string()
    }
}

/// Display name for our own account (`nickname` option -> `label` -> `localpart`).
pub fn own_display_name(account: Option<&AccountRow>) -> String {
    let Some(acc) = account else {
        return "You".to_string();
    };
    if let Some(nick) = acc.options.get("nickname").and_then(|v| v.as_str())
        && !nick.is_empty()
    {
        return nick.to_string();
    }
    let lp = localpart(&acc.jid);
    if !lp.is_empty() {
        lp.to_string()
    } else {
        acc.jid.clone()
    }
}

/// Display name for a message's sender.
pub fn sender_display_name(
    chat: &ChatRow,
    msg: &MessageRow,
    account: Option<&AccountRow>,
    contact: Option<&ContactRow>,
) -> String {
    if chat.chat_type == "groupchat" {
        return if msg.sender.is_empty() {
            "Someone".to_string()
        } else {
            msg.sender.clone()
        };
    }
    if msg.direction == 1 {
        return own_display_name(account);
    }
    if chat.chat_type == "pm" {
        let res = resource_part(&chat.jid);
        if !res.is_empty() {
            return res.to_string();
        }
    }
    let target = if msg.sender.is_empty() {
        &chat.jid
    } else {
        &msg.sender
    };
    jid_display_name(account, contact, target)
}

/// Display name for a reaction sender.
pub fn reactor_display_name(
    chat: &ChatRow,
    sender: &str,
    account: Option<&AccountRow>,
    contact: Option<&ContactRow>,
    occupant: Option<&OccupantRow>,
) -> String {
    if let Some(acc) = account
        && bare_jid(sender) == bare_jid(&acc.jid)
    {
        return "You".to_string();
    }
    if chat.chat_type == "groupchat" {
        return occupant
            .map(|o| o.nick.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| sender.to_string());
    }
    jid_display_name(account, contact, sender)
}
