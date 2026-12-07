//! Chat command parser for Ward's bridge (`model <card>` in DM, or `!model <card>` anywhere).

pub const ANYONE_COMMANDS: &[&str] = &["help", "status", "stop", "new", "clear", "model"];
pub const ADMIN_COMMANDS: &[&str] = &[
    "harness", "provider", "thinking", "invite", "join", "pending", "accept", "deny", "keys",
];
pub const NO_ARG_COMMANDS: &[&str] = &["help", "status", "stop", "new", "clear", "pending"];

pub fn is_admin_command(cmd: &str) -> bool {
    ADMIN_COMMANDS.contains(&cmd)
}

fn canonical_alias(token: &str) -> &str {
    match token {
        "approve" => "accept",
        "decline" => "deny",
        other => other,
    }
}

fn is_known_command(cmd: &str) -> bool {
    ANYONE_COMMANDS.contains(&cmd) || ADMIN_COMMANDS.contains(&cmd)
}

/// Return `Some((command, arg))` for a recognised command, or `None` so the message goes to the model.
///
/// `bare` allows the plain form (`model ada`, `help`). Commands that take no argument only match alone.
pub fn parse_command(body: &str, bare: bool) -> Option<(String, String)> {
    let text = body.trim();
    let (raw_cmd, raw_arg) = if let Some(rest) = text.strip_prefix('!') {
        let mut iter = rest.splitn(2, char::is_whitespace);
        let first = iter.next()?.trim();
        if first.is_empty() {
            return None;
        }
        let arg = iter.next().unwrap_or("").trim();
        (first.to_string(), arg.to_string())
    } else if bare {
        let mut iter = text.splitn(2, char::is_whitespace);
        let first = iter.next()?.trim().trim_end_matches(&[':', ','][..]);
        if first.is_empty() {
            return None;
        }
        let arg = iter.next().unwrap_or("").trim();
        (first.to_string(), arg.to_string())
    } else {
        return None;
    };

    let low = raw_cmd.to_ascii_lowercase();
    let cmd = canonical_alias(&low);
    if !is_known_command(cmd) {
        return None;
    }
    if NO_ARG_COMMANDS.contains(&cmd) && !raw_arg.is_empty() {
        return None;
    }
    Some((cmd.to_string(), raw_arg))
}
