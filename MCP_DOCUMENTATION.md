# IMT MCP Server

## Overview

`imt mcp` starts the Indicium Mail TUI as an MCP (Model Context Protocol) server. AI agents (Claude, GPT-4, etc.) can use it as a tool provider to read and manage email programmatically.

The server communicates over **stdin/stdout** using **newline-delimited JSON-RPC 2.0**, following the MCP 2024-11-05 specification. No network port is opened; the agent spawns the process and talks to it directly.

## Setup

### Prerequisites

- `imt` installed and at least one account configured (`imt add-account`)
- An MCP-compatible AI agent (Claude Desktop, any MCP client)

### Claude Desktop configuration

Add to `~/.config/claude/claude_desktop_config.json` (macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "indicium-mail": {
      "command": "imt",
      "args": ["mcp"],
      "env": {}
    }
  }
}
```

Restart Claude Desktop. The mail tools will appear automatically.

### Custom DB path

```json
{
  "mcpServers": {
    "indicium-mail": {
      "command": "imt",
      "args": ["--db", "/path/to/imt.sqlite3", "mcp"]
    }
  }
}
```

### Testing manually

```bash
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","clientInfo":{"name":"test","version":"1.0"}}}' | imt mcp
```

## Protocol

The server implements MCP 2024-11-05 over JSON-RPC 2.0.

### Handshake

1. Client sends `initialize`
2. Server responds with capabilities (`tools` support)
3. Client sends `initialized` notification
4. Client can now call `tools/list` and `tools/call`

### Session example

```jsonl
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","clientInfo":{"name":"claude","version":"1"}}}
← {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"imt-mcp","version":"0.3.0"}}}
→ {"jsonrpc":"2.0","method":"initialized","params":{}}
→ {"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
← {"jsonrpc":"2.0","id":2,"result":{"tools":[...]}}
→ {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_accounts","arguments":{}}}
← {"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"[...]"}],"isError":false}}
```

## Available Tools

### `list_accounts`
List all configured mail accounts.

**Parameters:** none

**Returns:** JSON array of accounts with `id`, `display_name`, `email`, `imap_host`, `imap_port`, `smtp_host`, `smtp_port`, `auth_type`.

---

### `list_folders`
List folders for an account.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `account_id` | string (UUID) | yes | Account ID from `list_accounts` |

**Returns:** JSON array with `id`, `name`, `path`, `role`, `message_count`, `unread_count`.

---

### `list_messages`
List messages in a folder.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `account_id` | string (UUID) | yes | Account ID |
| `folder_id` | string (UUID) | yes | Folder ID from `list_folders` |
| `limit` | integer | no | Max results (default 50) |
| `offset` | integer | no | Pagination offset (default 0) |

**Returns:** JSON array with `id`, `subject`, `from`, `date`, `snippet`, `flags`, `size`, `has_body`.

---

### `read_message`
Fetch the full body and attachment metadata of a message. Automatically downloads from IMAP if not yet cached.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Message ID from `list_messages` |

**Returns:** JSON object with `id`, `subject`, `from`, `to`, `cc`, `date`, `flags`, `body_text`, `body_html`, `snippet`, and `attachments` (array of objects with `index`, `part_id`, `filename`, `content_type`, `size`, `inline`, `content_id`).

**Errors:** if the IMAP body fetch returns no content (server unavailable, message moved, transient failure), the tool returns `body fetch returned no content` rather than empty `body_text`/`body_html`.

---

### `download_attachment`
Download an attachment from a message by `attachment_index` or `part_id` (as returned by `read_message`). Fetches the message body from IMAP to decode the attachment bytes.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Message ID from `list_messages` / `read_message` |
| `attachment_index` | integer | no* | 0-based index from `read_message`'s `attachments` array |
| `part_id` | string | no* | MIME `part_id` from `read_message`'s `attachments` array |
| `save_path` | string | no | Local file path (or existing directory) to save the attachment to |

*\*At least one of `attachment_index` or `part_id` is required.*

**Returns:** JSON object with `message_id`, `index`, `part_id`, `filename`, `content_type`, `size`, plus:
- When `save_path` is provided: `saved_path` (if `save_path` is an existing directory, the file is written inside it using a sanitized filename).
- When `save_path` is omitted and the attachment is small UTF-8 text (<= 256 KB): `encoding: "utf-8"` and `content`.
- When `save_path` is omitted and the attachment is binary, non-UTF-8, or > 256 KB: `saved_path` (temp file path) and `inline_omitted_reason` instead of inlining raw bytes.

---

### `search`
Full-text search across cached messages using SQLite FTS5, plus optional date filters in the query string.

**Date operators** (IMAP `INTERNALDATE`, local calendar days, Gmail-like):
- `after:YYYY-MM-DD` — `internal_date >=` start of that local day
- `before:YYYY-MM-DD` — `internal_date <` start of that local day
- A space after the colon is allowed (`after: 2024-06-15`)
- Relative: `today`, `yesterday`, `Nd` only (e.g. `after:7d`; bare digits like `after:7` are ignored)
- Bad / out-of-range values are ignored; duplicate operators: last wins
- Date-only queries (no text) are allowed; results are from the **local cache** only
- A query that is only ignored tokens (e.g. `after:nope`) returns **no rows** (not an unfiltered recent slice)

**Text vs TUI:** MCP/`SearchRepo` text uses SQLite FTS5 (subject/from/to/body). TUI `/` matches subject/from/snippet with token AND. Date operators are shared; combined text+date hit sets can differ.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `query` | string | yes | Search terms and optional `after:` / `before:` tokens |
| `account_id` | string (UUID) | no | Restrict to one account |
| `limit` | integer | no | Max results (default 25) |

**Returns:** JSON array of matching messages (same shape as `list_messages`). The `date` field is IMAP **INTERNALDATE** (RFC3339), matching `list_messages` and the `after:` / `before:` filter — not the header `Date:`.

---

### `send`
Send a new email.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `account_id` | string (UUID) | yes | Sending account |
| `to` | string | yes | Recipient(s), comma-separated |
| `subject` | string | yes | Subject line |
| `body` | string | yes | Plain-text body |
| `cc` | string | no | CC recipients, comma-separated |
| `bcc` | string | no | BCC recipients, comma-separated |
| `attachments` | array | no | Local file paths to attach. Each item is a path string, or an object `{path, filename}`. The file must exist and be readable; MIME type is inferred from the extension. |

**Returns:** `"Message sent successfully"` (with attachment count when any) or error.

---

### `reply`
Reply to a message.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Message to reply to |
| `body` | string | yes | Reply body |
| `reply_all` | boolean | no | Reply to all recipients (default false) |
| `attachments` | array | no | Local file paths to attach to the reply. Each item is a path string, or an object `{path, filename}`. The file must exist and be readable; MIME type is inferred from the extension. |

**Returns:** `"Reply sent successfully"` (with attachment count when any) or error.

---

### `mark_read`
Mark a message as read or unread.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Target message |
| `read` | boolean | no | true = mark read, false = mark unread (default true) |

**Returns:** `"Marked as read"` / `"Marked as unread"` or error.

---

### `toggle_flag`
Toggle the starred/flagged state of a message.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Target message |

**Returns:** `"Message flagged"` / `"Flag removed"` or error.

---

### `move_message`
Move a message to another folder.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Message to move |
| `folder_id` | string (UUID) | yes | Destination folder |

**Returns:** `"Message moved"` or error.

---

### `delete_message`
Move a message to Trash. Returns an error if no Trash folder is configured for the account.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Message to delete |

**Returns:** `"Message moved to Trash"` on success.

**Errors:** `"No Trash folder configured - cannot delete. Move to a folder instead."` when the account has no folder with the Trash role. Use `move_message` to move to a specific folder of your choice.

---

### `mark_as_spam`
Mark a message as spam: set the `$Junk` flag and move it to Junk/Spam.

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `message_id` | string (UUID) | yes | Message to mark as spam |

**Returns:** `"Marked as spam and moved to Junk"` on success. Errors if the account has no Junk folder.

**Errors:** `"No Junk folder configured - cannot mark as spam. Move to a folder instead."` when the account has no folder with the Junk role. If the move fails after `$Junk` was set, the tool clears `$Junk` best-effort and returns the move error.

---

### `sync_folder`
Trigger an explicit one-shot IMAP sync for a specific folder (updates the local cache).

**Parameters:**
| Name | Type | Required | Description |
|---|---|---|---|
| `account_id` | string (UUID) | yes | Account that owns the folder |
| `folder_id` | string (UUID) | yes | Folder to sync (from `list_folders`) |

**Returns:** `"Folder synced"` when IMAP sync ran; `"Folder skipped (not selectable)"` when the folder path is not selectable (e.g. bare `[Gmail]`) — no IMAP work, same gate as the sync engine.

**Errors:** Invalid/missing UUIDs; `folder_id not found` (including if the row disappears between lookup and sync); `folder_id does not belong to account_id` when the folder is from another account; IMAP/engine errors from the sync itself (including `account worker not running`). The call waits on the account worker and may fail with an IMAP job timeout (~45s) even if that sync later finishes in the background — wait briefly and re-check with `list_messages` / retry once if needed.

---

## Example agent workflow

```
Agent: list_accounts
→ [{ "id": "abc-123", "email": "you@gmail.com", ... }]

Agent: list_folders account_id=abc-123
→ [{ "id": "fold-1", "name": "INBOX", "role": "inbox", "unread_count": 3 }, ...]

Agent: list_messages account_id=abc-123 folder_id=fold-1 limit=10
→ [{ "id": "msg-1", "subject": "Hello", "from": "Alice <alice@example.com>", ... }]

Agent: read_message message_id=msg-1
→ { "subject": "Hello", "body_text": "Hi there!\n\nAlice" }

Agent: reply message_id=msg-1 body="Hi Alice, thanks for reaching out!"
→ "Reply sent successfully"
```

## Architecture

```
AI Agent (Claude, etc.)
    │  stdin/stdout JSON-RPC 2.0
    ▼
imt mcp (imt-mcp crate)
    │
    ├── Read tools → SQLite DB (imt-store) — zero network I/O
    │                  AccountRepo / FolderRepo / MessageRepo / SearchRepo
    │
    └── Write tools → SyncEngine (imt-sync) → IMAP / SMTP (imt-net)
                       send, reply, move, set_flag, fetch_body
```

Read operations (list, search) query the local SQLite cache directly - they are fast and work offline. `read_message` will fetch the body from IMAP the first time if it is not cached, then cache it locally.

Write operations go through the SyncEngine which manages IMAP/SMTP connections with TLS, OAuth2 token refresh, and retry logic.

## Credentials and security

Credentials are never sent to the AI agent. The `imt mcp` process loads them from the local secrets store (`~/.local/share/indicium-mail-tui/secrets/`) exactly as the TUI does. The agent only sees message content.

The transport caps each JSON-RPC line at **4 MB** to bound memory against a malformed or hostile client. Larger requests are rejected with an error.

Set `RUST_LOG=imt_mcp=debug` for verbose protocol logging.
