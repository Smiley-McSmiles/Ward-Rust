//! Markdown help menu generator for Ward's bridge.

use crate::cards::Card;

/// Render the Markdown help menu for the caller's tier, active card/model, and available cards.
pub fn render_help(
    is_admin: bool,
    current: &str,
    cards: &[Card],
    default: Option<&Card>,
    folder: &str,
    harnesses: &[String],
) -> String {
    let who = if is_admin { "admin" } else { "guest" };
    let model_desc = if is_admin {
        "Switch this chat to a card or a `provider/model`".to_string()
    } else {
        "Switch this chat to a card".to_string()
    };

    let mut rows: Vec<(String, String)> = vec![
        ("`help`".into(), "This menu".into()),
        (
            "`status`".into(),
            "Harness, model, thinking, and whether a turn is running".into(),
        ),
        ("`model <card-id>`".into(), model_desc),
        ("`model default`".into(), "Load your tier's default card".into()),
        ("`stop`".into(), "Stop the answer in flight".into()),
        ("`new` or `clear`".into(), "Start a fresh session".into()),
    ];

    if is_admin {
        let harness_list = harnesses
            .iter()
            .map(|h| format!("`{h}`"))
            .collect::<Vec<_>>()
            .join(", ");
        rows.extend([
            ("`thinking [mode]`".into(), "List or set the thinking mode".into()),
            (
                "`harness [name / list]`".into(),
                format!("List or switch harness ({harness_list})"),
            ),
            (
                "`provider [name / list]`".into(),
                "List or switch provider (e.g. `openrouter`, `venice`, `opencode`, `ollama`)".into(),
            ),
            ("`invite <jid> [room]`".into(), "Send a contact or room invite".into()),
            ("`join <room>`".into(), "Join a room".into()),
            ("`pending`".into(), "List requests waiting for a decision".into()),
            (
                "`approve [target]` / `deny [target]`".into(),
                "Accept or refuse a pending request".into(),
            ),
            (
                "`keys [refresh / reset]`".into(),
                "Show, refresh, or reset PQ, OMEMO, and Megolm keys for this chat".into(),
            ),
        ]);
    }

    let mut lines = vec![
        format!("## Ward bridge · {who}"),
        String::new(),
        format!("**This chat:** {current}"),
        String::new(),
        "### Commands".to_string(),
        String::new(),
        "| Command | What it does |".to_string(),
        "| --- | --- |".to_string(),
    ];

    for (cmd, desc) in rows {
        // Guard against raw pipe characters breaking Markdown table cells.
        let safe_cmd = cmd.replace('|', "/");
        let safe_desc = desc.replace('|', "/");
        lines.push(format!("| {safe_cmd} | {safe_desc} |"));
    }

    lines.extend([
        String::new(),
        "### Cards".to_string(),
        String::new(),
        format!("Folder: `{folder}`"),
        String::new(),
    ]);

    if cards.is_empty() {
        lines.push("_No cards yet. Add a card to that folder._".to_string());
    } else {
        for card in cards {
            let is_default = default
                .is_some_and(|d| d.id == card.id && d.source == card.source);
            let mark = if is_default { " *(default)*" } else { "" };
            lines.push(format!("- `{}`: {}{}", card.id, card.name, mark));
        }
        lines.push(String::new());
        lines.push(format!(
            "Pick one with `model <card-id>`, for example `model {}`.",
            cards[0].id
        ));
    }

    let example_id = cards
        .first()
        .map(|c| c.id.as_str())
        .unwrap_or("<card-id>");
    lines.push(String::new());
    lines.push(format!(
        "_Bare commands work in a direct chat. In a room, prefix them with `!`, for example `!model {example_id}`._"
    ));

    lines.join("\n")
}
