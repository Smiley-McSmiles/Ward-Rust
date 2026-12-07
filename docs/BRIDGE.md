# Headless Bot Bridge & MCP Guide

Ward can run without GTK as a headless XMPP daemon (`--headless`), expose a stdio MCP server (`--mcp`) and JSON Unix socket API (`--api`), and bridge encrypted (PQ / OMEMO 2 / OMEMO) or plain XMPP chats to AI coding harnesses (`--bridge`).

See [Agent Skill (`docs/agent/SKILL.md`)](agent/SKILL.md) for the MCP tool instructions you can drop into an agent's skill/prompt, and [`examples/agents/`](../examples/agents/) for ready-to-use OpenCode agent definitions (`ward-admin.md`, `ward-guest.md`, `ward-ops.md`).

---

## 1. Isolated System User & Account Setup

Create a dedicated system user (`UID < 1000`, `nologin` shell so it stays hidden from desktop login screens) with its home under `/var/lib/<bot>` so the agent cannot read your personal files:

```sh
sudo useradd -r -m -d /var/lib/bot-ward -s /usr/sbin/nologin bot-ward
```

Install your chosen harness binary into a shared path (such as `/usr/local/bin/`), then configure Ward's isolated profile as that user:

```sh
sudo bash -c 'cd /var/lib/bot-ward && exec runuser -u bot-ward -- env -i HOME=/var/lib/bot-ward PATH=/usr/local/bin:/usr/bin:/bin ward --profile bot --setup-agent --jid bot@example.org --owner you@example.org --harness opencode'
```

*(Running `runuser` from `/var/lib/bot-ward` avoids `PermissionDenied` if your personal home directory is `0700`.)*

---

## 2. Harness Setup Examples

### OpenCode (`opencode`) — Cloud Providers & Local Ollama

1. **Install the binary globally** (if it lives in `~/.opencode/bin/`):
   ```sh
   sudo install -m 0755 ~/.opencode/bin/opencode /usr/local/bin/opencode
   ```

2. **Configure Ward's MCP server** in `/var/lib/bot-ward/.config/opencode/opencode.json` (plain JSON, no comments, so Ward can also update `providers.ollama` settings dynamically):
   ```json
   {
     "mcp": {
       "ward": {
         "type": "local",
         "command": ["/usr/local/bin/ward", "--profile", "bot", "--mcp"],
         "enabled": true
       }
     }
   }
   ```

3. **Copy agent permissions** from [`examples/agents/`](../examples/agents/) into `/var/lib/bot-ward/.config/opencode/agents/`:
   - `ward-admin.md` (or `ward-ops.md`): full tools for owners
   - `ward-guest.md`: read-only tools for guests (no shell, edits, or subagents)

4. **Log in to cloud providers** (for OpenRouter, Venice, etc. — skip for local-only Ollama):
   ```sh
   sudo bash -c 'cd /var/lib/bot-ward && exec runuser -u bot-ward -- env -i HOME=/var/lib/bot-ward PATH=/usr/local/bin:/usr/bin:/bin opencode auth login --standalone'
   ```
   > **Note on `--standalone`:** If another user on the host already runs `opencode serve --service` (port `49374`), pass `--standalone` for `opencode auth login` / `auth list`. Ward's `opencode` adapter passes `--standalone` automatically whenever `attach_url` is unset.

5. **Configure `bridge.toml`** at `/var/lib/bot-ward/.local/share/ward-profiles/bot/config/bridge.toml`:
   ```toml
   [bridge]
   owners = ["you@example.org"]
   default_harness = "opencode"
   default_model = "openrouter/deepseek/deepseek-v4.1-flash-1017"
   guest_harness = "opencode"
   guest_model = "openrouter/deepseek/deepseek-v4.1-flash-1017"
   debounce_ms = 1200
   workdir = "/var/lib/bot-ward/workspaces"
   cards_dir = "/var/lib/bot-ward/.config/ward/models"
   admin_agent = "ward-admin"
   guest_agent = "ward-guest"

   [harnesses.opencode]
   timeout_s = 1800
   ```
   For a **local Ollama** bot, set `default_model = "ollama/gemma4:26b-64k"` (ensure Ollama is listening on `http://127.0.0.1:11434`).

6. **Install and start the sandboxed systemd service:**
   ```sh
   sudo ward --profile bot --headless --bridge --systemd --user bot-ward \
     --harness opencode --model openrouter/deepseek/deepseek-v4.1-flash-1017 \
     --workdir /var/lib/bot-ward/workspaces
   ```
   Ward generates `/etc/systemd/system/ward-bot.service` with `ProtectSystem=strict`, `ProtectHome=read-only`, and `ReadWritePaths=` scoped to `--workdir`, `.local/share`, `.local/state`, `.cache`, `.config/opencode`, and `.gemini`.

7. **Verify:**
   ```sh
   sudo systemctl status ward-bot.service
   sudo -u bot-ward -H env -i HOME=/var/lib/bot-ward PATH=/usr/local/bin:/usr/bin:/bin ward --profile bot --api status
   ```

---

### Antigravity CLI (`agy`)

1. **Install `agy` globally and register Ward's MCP server:**
   ```sh
   sudo useradd -r -m -d /var/lib/gemini -s /usr/sbin/nologin gemini
   sudo install -m 0755 ~/.local/bin/agy /usr/local/bin/agy
   sudo bash -c 'cd /var/lib/gemini && exec runuser -u gemini -- env -i HOME=/var/lib/gemini PATH=/usr/local/bin:/usr/bin:/bin ward --profile gemini-bot --setup-agent'
   sudo -u gemini -H agy mcp add ward -- ward --profile gemini-bot --mcp
   sudo -u gemini -H agy   # sign in once, then exit
   ```

2. **Install and start the systemd service:**
   ```sh
   sudo ward --profile gemini-bot --headless --bridge --systemd --user gemini \
     --harness agy --model hydrogen --workdir /var/lib/gemini/workspaces
   ```
   Ward runs `agy -p ... --mode auto --dangerously-skip-permissions`. (Each `agy` turn is stateless; no session file is stored.)

---

### Claude Code (`claude`) & OpenAI Codex (`codex`)

- **Claude Code:**
  ```sh
  sudo -u claude -H claude mcp add --transport stdio ward -- ward --profile claude-bot --mcp
  sudo ward --profile claude-bot --headless --bridge --systemd --user claude \
    --harness claude --workdir /var/lib/claude/workspaces
  ```
- **Codex CLI:**
  ```sh
  sudo -u codex -H codex mcp add ward -- ward --profile codex-bot --mcp
  sudo ward --profile codex-bot --headless --bridge --systemd --user codex \
    --harness codex --workdir /var/lib/codex/workspaces
  ```

---

## 3. Persona Cards (TOML)

Cards live in `[bridge] cards_dir` (default `<config dir>/models`), split by trust tier:

- `admin/*.toml` — visible to owners only
- `guest/*.toml` — visible to everyone
- `default.toml` (in `admin/`, `guest/`, or root) — loaded automatically for new chats

Example card (`~/.config/ward/models/admin/ada.toml`):

```toml
id = "ada"
name = "Ada (Story)"
base_model_id = "venice/deepseek-v4-1-flash-1017-uncensored"

[params]
system = """
You are {{char}}, talking to {{user}}.
"""
```

For `ollama/...` cards, `[params]` may also include `think`, `num_ctx`, `temperature`, `top_p`, `top_k`, and other Ollama sampling options; Ward writes them into `~/.config/opencode/opencode.json` (`providers.ollama.models.<id>`) when the card is selected.

To migrate existing `opencode-xmpp` JSON cards:

```sh
python3 tools/cards_to_toml.py /path/to/opencode-xmpp/models/bot /var/lib/bot-ward/.config/ward/models
```

---

## 4. Chat Commands & Persistence

In a **direct chat**, commands work bare (`help`, `model ada`) or with `!` (`!model ada`). In a **group chat**, only `!` is recognized.

| Command | Who | Action |
| --- | --- | --- |
| `help` | anyone | Markdown menu with commands for your tier and selectable cards |
| `status` | anyone | Active harness, card, model, thinking mode, running state, PQ & OMEMO |
| `model <card-id>` | anyone | Switch to a persona card (guests see `guest/` only) |
| `model default` | anyone | Reset to your tier's `default.toml` |
| `model <provider/model>` | admin | Switch model without a card (no persona applies) |
| `provider [name\|list]` | admin | Show, list, or switch provider (`openrouter`, `venice`, `opencode`, `ollama`) |
| `harness [name\|list]` | admin | List or switch harness (`agy`, `opencode`, `claude`, `codex`, `openclaw`, `hermes`) |
| `thinking [mode]` | admin | List or set thinking mode (`none`, `low`, `medium`, `high`) |
| `stop` | anyone | Stop the active turn |
| `new` / `clear` | anyone | Delete the OpenCode `ses_...` session (or bump nonce on other harnesses) and start fresh |
| `invite <jid> [room]` | admin | Send a contact or room invite |
| `join <room>` | admin | Join a MUC room |
| `pending` | admin | List pending contact requests, room invites, and tool clearances |
| `approve [target]` / `deny [target]` | admin | Approve or deny a pending request |

Per-chat selections (`harness`, `provider`, `card`, `model`, `thinking`, `nonce`) are saved in `state/bridge_state.json` and survive service restarts and reboots.
