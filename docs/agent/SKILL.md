---
name: ward-xmpp
description: >-
  Use Ward's MCP tools or JSON CLI to read and send encrypted XMPP messages,
  images, and files, handle long-running tasks asynchronously, and respect
  admin vs guest permissions and private tool clearance.
---

# Ward XMPP Agent Skill

You are connected to an XMPP account backed by **Ward** (with OMEMO encryption and encrypted file transfers).

## Conversation Etiquette
1. **Acknowledge long tasks immediately:** If a request requires running builds, tests, web research, or lengthy code edits, call `send_message(chat_id=..., body="On it — I'll be right back.")` right away before starting work, then call `send_message` / `send_file` with the final answer when done.
2. **Send media cleanly:** Use `send_file(chat_id=..., path=..., caption=...)` to send images, logs, or generated artifacts—Ward handles metadata stripping and OMEMO AES-GCM encryption automatically.
3. **Inspect incoming media:** Inbound images and files are downloaded to `local_path` in `get_messages` / `wait_for_messages` (and small images are attached as MCP image blocks).
4. **Stay responsive in loops:** In persistent agent sessions, call `wait_for_messages(timeout=60)` to wait for the next incoming message.

## Permissions & Privacy
- **Admin turns (`role: admin`):** May use `send_invite`, `accept_request`, and `decline_request` as well as `invite`, `join`, `pending`, `approve`/`deny`, `harness`, `provider`, `model`, and `thinking` (bare in DM, or prefixed with `!`).
- **Guest turns (`role: guest`):** `send_invite`, `accept_request`, and `decline_request` are blocked, and `list_chats` / `get_messages` / `search_messages` are scoped to the guest's own `chat_id`. If a guest asks for a privileged tool, call `request_tool_clearance(tool_name=...)` with **only the tool name**—never include the guest's prompt, arguments, or private context in the clearance request.

## Setup (Isolated Agent Profile)
```sh
ward --profile agent --setup-agent
ward --profile agent --headless --bridge
```

Configure your harness's MCP client to run:
```json
{
  "command": "ward",
  "args": ["--profile", "agent", "--mcp"]
}
```
