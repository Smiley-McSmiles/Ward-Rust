//! Ad-Hoc Commands (XEP-0050) and Server Administration (XEP-0133)
//! (mirrors `ward/core/admin.py`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use ward_xmpp::admin::{self, CommandStep, NS_ADMIN};
use ward_xmpp::forms::DataForm;

use crate::Core;
use crate::session::AccountSession;
use crate::{CoreError, Result};

pub struct AdminService {
    core: Weak<Core>,
    commands: RwLock<HashMap<i64, BTreeMap<String, String>>>,
}

impl AdminService {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            commands: RwLock::new(HashMap::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn drop_account(&self, account_id: i64) {
        self.commands.write().unwrap().remove(&account_id);
    }

    pub async fn list_commands(
        &self,
        session: &AccountSession,
        jid: Option<&str>,
    ) -> Result<Vec<(String, String, String)>> {
        let client = session.need_client()?;
        let target = jid.map(ToOwned::to_owned).unwrap_or_else(|| session.domain());
        let list = admin::list_commands(&client, Some(&target), Duration::from_secs(30)).await?;
        Ok(list)
    }

    pub async fn on_online(&self, session: &AccountSession, resumed: bool) -> Result<()> {
        if resumed {
            return Ok(());
        }
        let cmds = self.list_commands(session, None).await.unwrap_or_default();
        let mut map = BTreeMap::new();
        for (_j, node, name) in cmds {
            map.insert(node, name);
        }
        let is_admin = map.keys().any(|node| node.starts_with(NS_ADMIN));
        self.commands
            .write()
            .unwrap()
            .insert(session.account_id, map);
        if let Some(core) = self.core() {
            core.accounts.update_runtime(session.account_id, |acc| {
                acc.is_admin = is_admin;
            });
        }
        Ok(())
    }

    pub fn offers(&self, account_id: i64, key: &str) -> bool {
        let node = admin::admin_node(key);
        self.commands
            .read()
            .unwrap()
            .get(&account_id)
            .is_some_and(|m| m.contains_key(node))
    }

    pub fn commands_for(&self, account_id: i64) -> BTreeMap<String, String> {
        self.commands
            .read()
            .unwrap()
            .get(&account_id)
            .cloned()
            .unwrap_or_default()
    }

    pub async fn execute(
        &self,
        session: &AccountSession,
        jid: &str,
        node: &str,
    ) -> Result<CommandStep> {
        let client = session.need_client()?;
        let step = admin::execute(&client, jid, node, Duration::from_secs(60)).await?;
        Ok(step)
    }

    pub async fn advance(
        &self,
        session: &AccountSession,
        step: &CommandStep,
        action: &str,
        form: Option<&DataForm>,
    ) -> Result<CommandStep> {
        let client = session.need_client()?;
        let next = admin::advance(&client, step, action, form, Duration::from_secs(60)).await?;
        Ok(next)
    }

    pub async fn cancel(&self, session: &AccountSession, step: &CommandStep) {
        if let Ok(client) = session.need_client() {
            admin::cancel(&client, step, Duration::from_secs(20)).await;
        }
    }

    pub async fn run(
        &self,
        session: &AccountSession,
        key: &str,
        values: &[(&str, Vec<String>)],
        jid: Option<&str>,
    ) -> Result<CommandStep> {
        let client = session.need_client()?;
        let step = admin::run_one_shot(&client, key, values, jid, Duration::from_secs(60)).await?;
        Ok(step)
    }

    pub async fn stats(&self, session: &AccountSession) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let domain = session.domain();
        for key in [
            "get-registered-users-num",
            "get-online-users-num",
            "get-active-users-num",
        ] {
            if !self.offers(session.account_id, key) {
                continue;
            }
            if let Ok(step) = self
                .execute(session, &domain, admin::admin_node(key))
                .await
                && let Some(form) = step.form
            {
                for f in form.fields {
                    if !f.var.is_empty() && f.var != "FORM_TYPE" && !f.values.is_empty() {
                        out.insert(f.var.clone(), f.values[0].clone());
                    }
                }
            }
        }
        if !out.contains_key("onlineusersnum")
            && self.offers(session.account_id, "get-online-users-list")
            && let Ok(list) = self.jid_list(session, "get-online-users-list").await
        {
            out.insert("onlineusersnum".to_string(), list.len().to_string());
        }
        if self.offers(session.account_id, "uptime")
            && let Ok(step) = self
                .execute(session, &domain, admin::admin_node("uptime"))
                .await
        {
            let note_text: String = step
                .notes
                .iter()
                .map(|n| n.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let text = if !note_text.is_empty() {
                note_text
            } else {
                step.form
                    .and_then(|f| f.fields.into_iter().next())
                    .and_then(|f| f.values.into_iter().next())
                    .unwrap_or_default()
            };
            if !text.is_empty() {
                out.insert("uptime".to_string(), text);
            }
        }
        out
    }

    async fn jid_list(&self, session: &AccountSession, key: &str) -> Result<Vec<String>> {
        let step = self
            .run(session, key, &[("max_items", vec!["all".to_string()])], None)
            .await?;
        let mut out = BTreeSet::new();
        if let Some(form) = step.form {
            for f in form.fields {
                if f.field_type == ward_xmpp::forms::FieldType::JidMulti
                    || f.var.ends_with("userjids")
                    || f.var.ends_with("users")
                {
                    for v in f.values {
                        out.insert(v);
                    }
                }
            }
            for item in form.items {
                for vals in item.values() {
                    for v in vals {
                        if v.contains('@') {
                            out.insert(v.clone());
                        }
                    }
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    pub async fn users(&self, session: &AccountSession) -> (Vec<String>, &'static str) {
        if self.offers(session.account_id, "get-registered-users-list")
            && let Ok(list) = self.jid_list(session, "get-registered-users-list").await
        {
            return (list, "registered");
        }
        if self.offers(session.account_id, "get-online-users-list")
            && let Ok(list) = self.jid_list(session, "get-online-users-list").await
        {
            return (list, "online");
        }
        (Vec::new(), "")
    }

    pub async fn create_invite(&self, session: &AccountSession, contact_invite: bool) -> Result<String> {
        let key = if contact_invite { "invite" } else { "create-account" };
        let domain = session.domain();
        let mut step = self
            .execute(session, &domain, admin::admin_node(key))
            .await?;
        if step.form.is_some() && !step.finished() {
            let f = step.form.clone();
            step = self.advance(session, &step, "complete", f.as_ref()).await?;
        }
        if let Some(ref form) = step.form {
            for var in ["landing-url", "uri", "url"] {
                let v = form.value(var);
                if !v.is_empty() {
                    return Ok(v.to_string());
                }
            }
        }
        for n in step.notes {
            if n.text.contains("xmpp:") || n.text.contains("https://") {
                return Ok(n.text.trim().to_string());
            }
        }
        Err(CoreError::Other("the server did not return an invite".into()))
    }
}
