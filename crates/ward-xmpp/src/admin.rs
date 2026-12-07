//! Ad-Hoc Commands (XEP-0050) and Server Administration (XEP-0133).

use std::time::Duration;

use crate::client::XmppClient;
use crate::forms::{self, DataForm, FormKind};
use crate::xml::Element;
use crate::{Result, NS_DISCO_ITEMS};

pub const NS_COMMANDS: &str = "http://jabber.org/protocol/commands";
pub const NS_ADMIN: &str = "http://jabber.org/protocol/admin#";

pub fn admin_node(key: &str) -> &str {
    match key {
        "add-user" => "http://jabber.org/protocol/admin#add-user",
        "delete-user" => "http://jabber.org/protocol/admin#delete-user",
        "disable-user" => "http://jabber.org/protocol/admin#disable-user",
        "reenable-user" => "http://jabber.org/protocol/admin#reenable-user",
        "end-user-session" => "http://jabber.org/protocol/admin#end-user-session",
        "change-user-password" => "http://jabber.org/protocol/admin#change-user-password",
        "get-user-password" => "http://jabber.org/protocol/admin#get-user-password",
        "get-user-lastlogin" => "http://jabber.org/protocol/admin#get-user-lastlogin",
        "user-stats" => "http://jabber.org/protocol/admin#user-stats",
        "get-registered-users-num" => "http://jabber.org/protocol/admin#get-registered-users-num",
        "get-disabled-users-num" => "http://jabber.org/protocol/admin#get-disabled-users-num",
        "get-online-users-num" => "http://jabber.org/protocol/admin#get-online-users-num",
        "get-active-users-num" => "http://jabber.org/protocol/admin#get-active-users-num",
        "get-registered-users-list" => "http://jabber.org/protocol/admin#get-registered-users-list",
        "get-online-users-list" => "http://jabber.org/protocol/admin#get-online-users-list",
        "get-online-users" => "http://jabber.org/protocol/admin#get-online-users",
        "announce" => "http://jabber.org/protocol/admin#announce",
        "set-motd" => "http://jabber.org/protocol/admin#set-motd",
        "edit-motd" => "http://jabber.org/protocol/admin#edit-motd",
        "delete-motd" => "http://jabber.org/protocol/admin#delete-motd",
        "set-welcome" => "http://jabber.org/protocol/admin#set-welcome",
        "restart" => "http://jabber.org/protocol/admin#restart",
        "shutdown" => "http://jabber.org/protocol/admin#shutdown",
        // Prosody extras
        "reload" => "http://prosody.im/protocol/modules#reload",
        "load" => "http://prosody.im/protocol/modules#load",
        "unload" => "http://prosody.im/protocol/modules#unload",
        "list-modules" => "http://prosody.im/protocol/modules#list",
        "config-reload" => "http://prosody.im/protocol/config#reload",
        "invite" => "urn:xmpp:invite#invite",
        "create-account" => "urn:xmpp:invite#create-account",
        "uptime" => "uptime",
        "global-reload" => "http://prosody.im/protocol/modules#global-reload",
        "s2s-list" => "http://prosody.im/protocol/s2s#list",
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    Info,
    Warn,
    Error,
}

impl NoteKind {
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "warn" => Self::Warn,
            "error" => Self::Error,
            _ => Self::Info,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub kind: NoteKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStatus {
    Executing,
    Completed,
    Canceled,
}

impl CommandStatus {
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "completed" => Self::Completed,
            "canceled" => Self::Canceled,
            _ => Self::Executing,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStep {
    pub jid: String,
    pub node: String,
    pub sessionid: String,
    pub status: CommandStatus,
    pub form: Option<DataForm>,
    pub notes: Vec<Note>,
    pub actions: Vec<String>,
    pub default_action: String,
}

impl CommandStep {
    pub fn finished(&self) -> bool {
        matches!(
            self.status,
            CommandStatus::Completed | CommandStatus::Canceled
        )
    }
}

pub fn parse_command(jid: &str, node: &str, res: &Element) -> CommandStep {
    let Some(cmd) = res.child("command", NS_COMMANDS) else {
        return CommandStep {
            jid: jid.to_string(),
            node: node.to_string(),
            sessionid: String::new(),
            status: CommandStatus::Completed,
            form: None,
            notes: Vec::new(),
            actions: Vec::new(),
            default_action: String::new(),
        };
    };

    let notes = cmd
        .children("note", NS_COMMANDS)
        .into_iter()
        .map(|n| Note {
            kind: NoteKind::from_str_lossy(n.attr("type").unwrap_or("info")),
            text: n.text(),
        })
        .collect();

    let mut actions = Vec::new();
    let mut default_action = String::new();
    if let Some(acts) = cmd.child("actions", NS_COMMANDS) {
        default_action = acts.attr("execute").unwrap_or("").to_string();
        for a in acts.all_children() {
            actions.push(a.name.clone());
        }
        if !default_action.is_empty() && !actions.contains(&default_action) {
            actions.push(default_action.clone());
        }
    }

    CommandStep {
        jid: jid.to_string(),
        node: node.to_string(),
        sessionid: cmd.attr("sessionid").unwrap_or("").to_string(),
        status: CommandStatus::from_str_lossy(cmd.attr("status").unwrap_or("executing")),
        form: forms::find(cmd, Some(res)),
        notes,
        actions,
        default_action,
    }
}

pub fn build_execute(node: &str) -> Element {
    Element::new("command", NS_COMMANDS)
        .with_attr("node", node)
        .with_attr("action", "execute")
}

pub fn build_advance(step: &CommandStep, action: &str, form: Option<&DataForm>) -> Element {
    let act = if !action.is_empty() {
        action
    } else if !step.default_action.is_empty() {
        step.default_action.as_str()
    } else {
        "complete"
    };

    let mut c = Element::new("command", NS_COMMANDS)
        .with_attr("node", &step.node)
        .with_attr("sessionid", &step.sessionid);
    if act != "execute" {
        c.set_attr("action", act);
    }
    if act != "cancel"
        && let Some(f) = form {
            c.add_child(forms::to_element(f, FormKind::Submit, false));
        }
    c
}

pub async fn list_commands(
    client: &XmppClient,
    jid: Option<&str>,
    timeout: Duration,
) -> Result<Vec<(String, String, String)>> {
    let target = match jid {
        Some(j) if !j.is_empty() => j.to_string(),
        _ => client.bound_jid().await.domain().to_string(),
    };
    let q = Element::new("query", NS_DISCO_ITEMS).with_attr("node", NS_COMMANDS);
    let res = client.iq("get", Some(&target), q, timeout).await?;
    Ok(res
        .find_descendants("item", NS_DISCO_ITEMS)
        .into_iter()
        .map(|i| {
            let item_jid = i.attr("jid").unwrap_or("").to_string();
            let item_node = i.attr("node").unwrap_or("").to_string();
            let item_name = i
                .attr("name")
                .filter(|s| !s.is_empty())
                .unwrap_or(&item_node)
                .to_string();
            (item_jid, item_node, item_name)
        })
        .collect())
}

pub async fn execute(
    client: &XmppClient,
    jid: &str,
    node: &str,
    timeout: Duration,
) -> Result<CommandStep> {
    let res = client
        .iq("set", Some(jid), build_execute(node), timeout)
        .await?;
    Ok(parse_command(jid, node, &res))
}

pub async fn advance(
    client: &XmppClient,
    step: &CommandStep,
    action: &str,
    form: Option<&DataForm>,
    timeout: Duration,
) -> Result<CommandStep> {
    let c = build_advance(step, action, form);
    let res = client.iq("set", Some(&step.jid), c, timeout).await?;
    Ok(parse_command(&step.jid, &step.node, &res))
}

pub async fn cancel(client: &XmppClient, step: &CommandStep, timeout: Duration) {
    if step.finished() || step.sessionid.is_empty() {
        return;
    }
    let _ = advance(client, step, "cancel", None, timeout).await;
}

pub async fn run_one_shot(
    client: &XmppClient,
    key: &str,
    values: &[(&str, Vec<String>)],
    jid: Option<&str>,
    timeout: Duration,
) -> Result<CommandStep> {
    let target = match jid {
        Some(j) if !j.is_empty() => j.to_string(),
        _ => client.bound_jid().await.domain().to_string(),
    };
    let node = admin_node(key);
    let mut step = execute(client, &target, node, timeout).await?;
    if step.finished() || step.form.is_none() {
        return Ok(step);
    }
    let mut form = step.form.take().unwrap();
    for (k, vs) in values {
        form.set_values(k, vs.clone());
    }
    let action = if step.actions.is_empty() || step.actions.iter().any(|a| a == "complete") {
        "complete"
    } else if !step.default_action.is_empty() {
        step.default_action.as_str()
    } else {
        "next"
    };
    advance(client, &step, action, Some(&form), timeout).await
}
