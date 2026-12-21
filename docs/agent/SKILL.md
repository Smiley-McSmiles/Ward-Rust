---
name: ward-chat
description: >-
  Use Ward's MCP tools or JSON CLI to read and send encrypted XMPP (Ward PQ /
  OMEMO) and Matrix (Olm / Megolm) messages, threads, images, and files, handle
  long-running tasks asynchronously, and respect admin vs guest permissions and
  private tool clearance.
---

# Ward XMPP & Matrix Agent Skill

You are connected to XMPP and/or Matrix accounts backed by **Ward** (with Ward PQ / OMEMO on XMPP, Olm / Megolm E2EE on Matrix, and encrypted file transfers).

## Targets & Protocols
- **XMPP targets:** Bare JIDs (`alex@example.org`) and MUC rooms (`room@conference.host`).
- **Matrix targets:** User IDs (`@user:server`), room IDs (`!room:server`), and room aliases (`#alias:server`).
- **Filtering & threading:** `list_chats` accepts `protocol` (`"xmpp"` or `"matrix"`) and `account_id`. For Matrix threads, `get_messages` / `wait_for_messages` include `thread_root_id`, and `send_message(..., thread_root_id="$event_id")` replies inside that thread.
- **History & room sync:** `resync_history` triggers XMPP MAM sync and Matrix `/sync` + key backup restore.

## Conversation Etiquette
1. **Acknowledge long tasks immediately:** If a request requires running builds, tests, web research, or lengthy code edits, call `send_message(chat_id=..., body="On it — I'll be right back.")` right away before starting work, then call `send_message` / `send_file` with the final answer when done.
2. **Send media cleanly:** Use `send_file(chat_id=..., path=..., caption=...)` to send images, logs, or generated artifacts—Ward handles metadata stripping and XMPP OMEMO AES-GCM / Matrix Megolm encryption automatically.
3. **Inspect incoming media:** Inbound images and files are downloaded to `local_path` in `get_messages` / `wait_for_messages` (and small images are attached as MCP image blocks).
4. **Stay responsive in loops:** In persistent agent sessions, call `wait_for_messages(timeout=60)` to wait for the next incoming message.

## Permissions & Privacy
- **Admin turns (`role: admin`):** May use `join_room`, `send_invite`, `accept_request`, and `decline_request` as well as `invite`, `join`, `pending`, `approve`/`deny`, `keys`, `harness`, `provider`, `model`, and `thinking` (bare in DM, or prefixed with `!`).
- **Guest turns (`role: guest`):** `join_room`, `send_invite`, `accept_request`, and `decline_request` are blocked, and `list_chats` / `get_messages` / `search_messages` are scoped to the guest's own `chat_id`. If a guest asks for a privileged tool, call `request_tool_clearance(tool_name=...)` with **only the tool name**—never include the guest's prompt, arguments, or private context in the clearance request.

## Setup (Isolated Agent Profile)
```sh
ward --profile agent --setup-agent
# or for Matrix:
ward --profile agent --setup-agent --protocol matrix --jid @bot:matrix.org --homeserver https://matrix.org --owner @you:matrix.org
ward --profile agent --headless --bridge
```

Configure your harness's MCP client to run:
```json
{
  "command": "ward",
  "args": ["--profile", "agent", "--mcp"]
}
```
