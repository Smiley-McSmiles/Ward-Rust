//! Model Context Protocol (MCP) stdio JSON-RPC 2.0 server for Ward (`2024-11-05`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::{ApiClient, ApiHandler};
use crate::{BridgeError, Result};

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

pub const ADMIN_ONLY_TOOLS: &[&str] = &[
    "send_invite",
    "accept_request",
    "decline_request",
    "join_room",
];

pub fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "ward_status",
            "description": "Check Ward connection status, enabled XMPP and Matrix accounts, PQ / OMEMO / PGP / Matrix (Megolm) E2EE availability, preferred protocol, and unread count.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        }),
        json!({
            "name": "resync_history",
            "description": "Trigger history sync across connected XMPP (MAM) and Matrix (/sync + key backup restore) accounts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": {"type": "integer"},
                },
            },
        }),
        json!({
            "name": "join_room",
            "description": "Admin-only: join a Matrix room (!room:server or #alias:server) or XMPP MUC (room@conference.host).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "room": {"type": "string", "description": "Matrix room ID (!room:server), alias (#alias:server), or XMPP MUC bare JID (room@conference.host)."},
                    "account_id": {"type": "integer"},
                    "via": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Optional Matrix homeserver names to join through."
                    },
                },
                "required": ["room"],
            },
        }),
        json!({
            "name": "list_chats",
            "description": "List recent XMPP and Matrix chats, DMs, spaces, and group rooms with protocol, unread counts, and previews.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 50},
                    "unread_only": {"type": "boolean", "default": false},
                    "account_id": {"type": "integer", "description": "Filter chats to a specific account ID."},
                    "protocol": {"type": "string", "enum": ["xmpp", "matrix"], "description": "Filter chats by protocol (xmpp or matrix)."},
                },
            },
        }),
        json!({
            "name": "get_messages",
            "description": "Read recent messages (including Matrix threads) and attachment file paths/images from an XMPP or Matrix chat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_id": {"type": "integer"},
                    "jid": {"type": "string", "description": "Contact JID, Matrix user ID (@user:server), or room ID/JID (!room:server, #alias:server, room@conference.host) if chat_id is omitted."},
                    "account_id": {"type": "integer"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 30},
                    "before_id": {"type": "integer", "default": 0},
                },
            },
        }),
        json!({
            "name": "search_messages",
            "description": "Search message text across chats or within a specific chat_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "chat_id": {"type": "integer"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20},
                },
                "required": ["query"],
            },
        }),
        json!({
            "name": "wait_for_messages",
            "description": "Long-poll until a new incoming XMPP or Matrix message arrives (or timeout expires).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout": {"type": "number", "minimum": 0.1, "maximum": 300, "default": 60},
                    "chat_id": {"type": "integer"},
                },
            },
        }),
        json!({
            "name": "send_message",
            "description": "Send a text message (encrypted with Ward PQ / OMEMO on XMPP or Megolm E2EE on Matrix when enabled, optionally in a Matrix thread via thread_root_id) to a chat_id, XMPP JID, or Matrix ID (@user:server, !room:server, #alias:server).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_id": {"type": "integer"},
                    "jid": {"type": "string", "description": "Target XMPP JID, Matrix user ID (@user:server), or room ID/alias (!room:server, #alias:server)."},
                    "account_id": {"type": "integer"},
                    "body": {"type": "string"},
                    "reply_to_id": {"type": "integer"},
                    "thread_root_id": {"type": "string", "description": "Optional Matrix thread root event ID ($event_id) to reply inside a thread."},
                },
                "required": ["body"],
            },
        }),
        json!({
            "name": "send_file",
            "description": "Upload and send an image or file (encrypted with PQ/OMEMO on XMPP or Megolm E2EE on Matrix when enabled) to a chat_id, XMPP JID, or Matrix ID (@user:server, !room:server, #alias:server).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_id": {"type": "integer"},
                    "jid": {"type": "string", "description": "Target XMPP JID, Matrix user ID (@user:server), or room ID/alias (!room:server, #alias:server)."},
                    "account_id": {"type": "integer"},
                    "path": {"type": "string"},
                    "caption": {"type": "string", "default": ""},
                },
                "required": ["path"],
            },
        }),
        json!({
            "name": "send_reaction",
            "description": "Send an emoji reaction to a message.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat_id": {"type": "integer"},
                    "message_id": {"type": "integer"},
                    "emoji": {"type": "string"},
                },
                "required": ["chat_id", "message_id", "emoji"],
            },
        }),
        json!({
            "name": "mark_read",
            "description": "Mark all messages in a chat as read.",
            "inputSchema": {
                "type": "object",
                "properties": {"chat_id": {"type": "integer"}},
                "required": ["chat_id"],
            },
        }),
        json!({
            "name": "list_requests",
            "description": "List pending contact/message requests (including encryption protocol and pre-quantum warning flag) and room invites.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        }),
        json!({
            "name": "send_invite",
            "description": "Admin-only: send an XMPP contact invite, XMPP MUC room invite, or Matrix room invite / DM (@user:server, !room:server).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "jid": {"type": "string"},
                    "room": {"type": "string"},
                    "chat_id": {"type": "integer"},
                    "reason": {"type": "string", "default": ""},
                    "account_id": {"type": "integer"},
                },
                "required": ["jid"],
            },
        }),
        json!({
            "name": "accept_request",
            "description": "Admin-only: accept a pending contact request or room invite.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "jid": {"type": "string"},
                    "room": {"type": "string"},
                    "account_id": {"type": "integer"},
                },
            },
        }),
        json!({
            "name": "decline_request",
            "description": "Admin-only: decline/deny a pending contact request or room invite.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "jid": {"type": "string"},
                    "room": {"type": "string"},
                    "block": {"type": "boolean", "default": false},
                    "spam": {"type": "boolean", "default": false},
                    "account_id": {"type": "integer"},
                },
            },
        }),
        json!({
            "name": "request_tool_clearance",
            "description": "Ask the assigned admin to approve or deny use of a tool during a guest turn (only sends the tool name, keeping the guest's prompt and arguments private).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tool_name": {"type": "string"},
                    "requester_jid": {"type": "string"},
                    "timeout": {"type": "number", "minimum": 5, "maximum": 300, "default": 120},
                },
                "required": ["tool_name"],
            },
        }),
    ]
}

pub fn tool_to_method(name: &str) -> Option<&'static str> {
    match name {
        "ward_status" => Some("status"),
        "resync_history" => Some("resync_history"),
        "join_room" => Some("join_room"),
        "list_chats" => Some("list_chats"),
        "get_messages" => Some("get_messages"),
        "search_messages" => Some("search_messages"),
        "wait_for_messages" => Some("wait_for_messages"),
        "send_message" => Some("send_message"),
        "send_file" => Some("send_file"),
        "send_reaction" => Some("send_reaction"),
        "mark_read" => Some("mark_read"),
        "list_requests" => Some("list_requests"),
        "send_invite" => Some("send_invite"),
        "accept_request" => Some("accept_request"),
        "decline_request" => Some("decline_request"),
        "request_tool_clearance" => Some("request_tool_clearance"),
        _ => None,
    }
}

/// Attach inline MCP image blocks for small downloaded image attachments.
pub fn collect_image_blocks(result: &Value) -> Vec<Value> {
    let mut items = Vec::new();
    if let Some(msgs) = result.get("messages").and_then(|v| v.as_array()) {
        for entry in msgs {
            if let Some(inner) = entry.get("message").filter(|v| v.is_object()) {
                items.push(inner);
            } else if entry.is_object() {
                items.push(entry);
            }
        }
    }

    let mut blocks = Vec::new();
    for msg in items {
        let Some(atts) = msg.get("attachments").and_then(|v| v.as_array()) else {
            continue;
        };
        for att in atts {
            let mime = att.get("mime").and_then(|v| v.as_str()).unwrap_or("");
            let path = att.get("local_path").and_then(|v| v.as_str()).unwrap_or("");
            if !mime.starts_with("image/") || path.is_empty() {
                continue;
            }
            let p = Path::new(path);
            if !p.is_file() {
                continue;
            }
            let Ok(meta) = std::fs::metadata(p) else {
                continue;
            };
            if meta.len() as usize > MAX_IMAGE_BYTES {
                continue;
            }
            if let Ok(bytes) = std::fs::read(p) {
                blocks.push(json!({
                    "type": "image",
                    "data": B64.encode(&bytes),
                    "mimeType": mime,
                }));
            }
        }
    }
    blocks
}

pub fn format_tool_result(tool_name: &str, result: &Value) -> Value {
    let text = serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    let mut content = vec![json!({"type": "text", "text": text})];
    if tool_name == "get_messages" || tool_name == "wait_for_messages" {
        content.extend(collect_image_blocks(result));
    }
    json!({
        "content": content,
        "isError": false,
    })
}

pub trait RpcCaller: Send + Sync {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;
}

impl RpcCaller for Arc<ApiHandler> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        _timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move { self.dispatch(method, params).await })
    }
}

struct DaemonCaller {
    client: ApiClient,
    sock_path: PathBuf,
}

impl RpcCaller for DaemonCaller {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            match self.client.call(method, params, Some(timeout)).await {
                Ok(v) => Ok(v),
                Err(BridgeError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    Err(BridgeError::Other(format!(
                        "Ward daemon is not running at {}. Start it with `ward --headless --bridge` (or `--profile <name>`).",
                        self.sock_path.display()
                    )))
                }
                Err(e) => Err(e),
            }
        })
    }
}

/// Stdio JSON-RPC 2.0 MCP server delegating to an `RpcCaller`.
pub struct McpServer<C: RpcCaller> {
    caller: C,
}

impl<C: RpcCaller> McpServer<C> {
    pub fn new(caller: C) -> Self {
        Self { caller }
    }

    pub async fn handle_request(&self, req: &Value) -> Option<Value> {
        let role = std::env::var("WARD_BRIDGE_ROLE").unwrap_or_default();
        let chat_id = std::env::var("WARD_CHAT_ID").unwrap_or_default();
        self.handle_request_with_env(req, &role, &chat_id).await
    }

    pub async fn handle_request_with_env(
        &self,
        req: &Value,
        bridge_role: &str,
        scoped_chat_id: &str,
    ) -> Option<Value> {
        let req_id = req.get("id").filter(|v| !v.is_null()).cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "notifications/initialized" || req_id.is_none() {
            return None;
        }
        let id = req_id.unwrap();

        match method {
            "initialize" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "ward",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                },
            })),
            "ping" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {},
            })),
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tools() },
            })),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let mut args = params
                    .get("arguments")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();

                if bridge_role == "guest" {
                    if ADMIN_ONLY_TOOLS.contains(&name) {
                        return Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": format!("Permission denied: {name} is admin-only.")}],
                                "isError": true,
                            },
                        }));
                    }
                    if !scoped_chat_id.is_empty() {
                        if matches!(name, "search_messages" | "wait_for_messages")
                            && !args.contains_key("chat_id")
                            && let Ok(cid) = scoped_chat_id.parse::<i64>()
                        {
                            args.insert("chat_id".to_string(), json!(cid));
                        }
                        if matches!(
                            name,
                            "get_messages"
                                | "send_message"
                                | "send_file"
                                | "send_reaction"
                                | "mark_read"
                        ) && args.contains_key("jid")
                        {
                            return Some(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{"type": "text", "text": "Permission denied: guest sessions can only access their own chat."}],
                                    "isError": true,
                                },
                            }));
                        }
                        if let Some(cid_val) = args.get("chat_id") {
                            let cid_str = match cid_val {
                                Value::Number(n) => n.to_string(),
                                Value::String(s) => s.clone(),
                                _ => cid_val.to_string(),
                            };
                            if cid_str != scoped_chat_id {
                                return Some(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [{"type": "text", "text": "Permission denied: guest sessions can only access their own chat."}],
                                        "isError": true,
                                    },
                                }));
                            }
                        }
                    }
                }

                let Some(rpc_method) = tool_to_method(name) else {
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": format!("Unknown tool: {name}")}],
                            "isError": true,
                        },
                    }));
                };

                let timeout_s = match rpc_method {
                    "wait_for_messages" => {
                        args.get("timeout").and_then(|v| v.as_f64()).unwrap_or(60.0) + 5.0
                    }
                    "request_tool_clearance" => {
                        args.get("timeout").and_then(|v| v.as_f64()).unwrap_or(120.0) + 5.0
                    }
                    _ => 60.0,
                };

                match self
                    .caller
                    .call(rpc_method, Value::Object(args), Duration::from_secs_f64(timeout_s))
                    .await
                {
                    Ok(mut res) => {
                        if bridge_role == "guest"
                            && name == "list_chats"
                            && !scoped_chat_id.is_empty()
                            && let Some(obj) = res.as_object_mut()
                            && let Some(chats) = obj.get_mut("chats").and_then(|v| v.as_array_mut())
                        {
                            chats.retain(|c| {
                                c.get("id")
                                    .and_then(|v| v.as_i64())
                                    .map(|id| id.to_string() == scoped_chat_id)
                                    .unwrap_or(false)
                            });
                        }
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": format_tool_result(name, &res),
                        }))
                    }
                    Err(e) => Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": e.to_string()}],
                            "isError": true,
                        },
                    })),
                }
            }
            _ => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {method}"),
                },
            })),
        }
    }

    pub async fn serve_stdio(&self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut lines = BufReader::new(stdin).lines();

        while let Some(line) = lines.next_line().await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let out = match serde_json::from_str::<Value>(trimmed) {
                Ok(req) => self.handle_request(&req).await,
                Err(e) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": e.to_string() },
                })),
            };
            if let Some(resp) = out {
                let mut text = serde_json::to_string(&resp)?;
                text.push('\n');
                stdout.write_all(text.as_bytes()).await?;
                stdout.flush().await?;
            }
        }
        Ok(())
    }
}

pub async fn run_stdio(sock_path: PathBuf) -> Result<i32> {
    let caller = DaemonCaller {
        client: ApiClient::new(sock_path.clone()),
        sock_path,
    };
    McpServer::new(caller).serve_stdio().await?;
    Ok(0)
}

pub async fn run_mcp(sock_path: PathBuf) -> Result<i32> {
    run_stdio(sock_path).await
}
