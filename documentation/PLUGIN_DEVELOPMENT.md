# HexForge Plugin Development Guide

This guide documents how to write plugins for **HexForge**, a fast Linux GUI hex editor. The plugin system uses an **out-of-process JSON-over-stdio protocol** — plugins are separate processes (scripts, binaries, anything executable) that communicate with the host via newline-delimited JSON messages over stdin/stdout.

---

## Table of Contents

1. [Architecture Overview](#architecture-overview)
2. [Plugin Discovery & Manifest](#plugin-discovery--manifest)
3. [Protocol Specification](#protocol-specification)
4. [Capabilities](#capabilities)
5. [Writing a Plugin (Python Example)](#writing-a-plugin-python-example)
6. [Request/Response Reference](#requestresponse-reference)
7. [Best Practices](#best-practices)
8. [Debugging Plugins](#debugging-plugins)

---

## Architecture Overview

![plugin_dev.png](plugins/plugin_dev.png)

- **Isolation**: A crashing plugin cannot corrupt the editor state.
- **Language-agnostic**: Plugins can be written in Python, Rust, Go, Node, shell, etc.
- **Overwrite-only edits**: Plugins propose byte edits; the host validates bounds before applying.
- **Async from the host's perspective**: The host sends a request, continues the GTK main loop, and polls for the response on a short timer.

---

## Plugin Discovery & Manifest

### Search Directories

HexForge looks for plugins in (in order):

1. `$HEXFORGE_PLUGIN_PATH` — colon-separated list of directories (like `PATH`).
2. `$XDG_DATA_HOME/hexforge/plugins` (default `~/.local/share/hexforge/plugins`).
3. `./plugins` — a `plugins` directory next to the binary (dev convenience).

In each directory, **every subdirectory containing a `plugin.toml`** is treated as one plugin. The first discovered `plugin.toml` for a given plugin `id` wins; duplicates are ignored.

### `plugin.toml` Format

```toml
id = "my-plugin"           # required: lowercase, digits, '-', '_'
name = "My Plugin"         # optional, defaults to id
version = "1.0.0"          # optional, defaults to "0.0.0"
description = "Does things" # optional
command = "python3"        # required: executable to run
args = ["{plugin_dir}/main.py"]  # required: args; {plugin_dir} is replaced

[capabilities]             # optional table: boolean flags
inspect = true
commands = true
transform = false
annotations = true
analyze = false
```

**Equivalent inline capabilities array** (also accepted):

```toml
capabilities = ["inspect", "commands", "annotations"]
```

The `capabilities` table and the inline array can be used together; they are merged and deduplicated.

### Valid Capability Names

| Capability | Purpose |
|------------|---------|
| `inspect` | Show custom fields in the inspector sidebar for the current caret/selection. |
| `commands` | Contribute user-invokable commands to the plugin menu. |
| `transform` | Transform a byte selection (overwrite) — e.g., XOR, base64, rot13. |
| `annotations` | Provide per-byte annotations (comments, labels, bookmarks) for a range. |
| `analyze` | Run whole-file or range analysis and return annotations + bookmarks. |

---

## Protocol Specification

### Transport

- **One JSON object per line** on stdin/stdout.
- UTF-8 encoded.
- Host sends **requests**, plugin replies with **responses** (same `id`).
- Request timeout: **5 seconds** (host kills plugin on timeout).
- Host sets `protocol` field to `1` (current `PROTOCOL_VERSION`).

### Request Envelope (Host → Plugin)

```json
{
  "id": 1,
  "protocol": 1,
  "op": "hello",
  "file": "/path/to/file.bin",      // optional, present when a file is open
  "offset": 123,                    // caret offset
  "file_len": 4096,                 // file size in bytes
  "selection_start": 100,           // optional
  "selection_end": 200,             // optional
  "selection_hex": "DEADBEEF",      // optional, hex string of selected bytes
  "command": "cmd_id",              // for invoke_command
  "arg": "user argument",           // for commands that take an arg
  "start": 0,                       // for get_annotations / analyze
  "end": 4095,                      // for get_annotations / analyze
  "length": 256,                    // for analyze / transform_selection
  "bytes_hex": "CAFEBABE",          // for transform_selection
  "comment": "user text"            // for set_annotation
}
```

Only fields relevant to the `op` are included.

### Response Envelope (Plugin → Host)

```json
{
  "id": 1,
  "ok": true,
  "name": "Plugin Name",         // hello only
  "version": "1.0.0",            // hello only
  "capabilities": ["inspect"],   // hello only
  "message": "OK",               // most ops
  "error": "description",        // when ok: false
  "fields": [                    // inspect
    {"label": "Label", "value": "Value"}
  ],
  "commands": [                  // list_commands
    {"id": "cmd1", "name": "Do Thing", "description": "Does a thing"}
  ],
  "edits": [                     // invoke_command, transform_selection
    {"offset": 100, "hex": "DEADBEEF"}
  ],
  "annotations": [               // get_annotations, analyze, invoke_command, set_annotation
    {"offset": 100, "length": 4, "label": "label", "comment": "comment text"}
  ],
  "bookmarks": [100, 200, 300],  // analyze, list_commands (optional)
  "bytes_hex": "FEEDFACE"        // transform_selection
}
```

**Error response** (any op):

```json
{"id": 1, "ok": false, "error": "select bytes first"}
```

---

## Capabilities

### 1. `inspect` — `op: "inspect"`

Called when the inspector sidebar needs to show data for the current caret/selection.

**Request fields**: `file`, `offset`, `file_len`, `selection_start`, `selection_end`.

**Response**: `fields` array of `{label, value}` strings.

### 2. `commands` — `op: "list_commands"`

Called to populate the plugin menu. Return a list of command descriptors.

**Response**: `commands` array of `{id, name, description}`.

### 3. `commands` — `op: "invoke_command"`

Called when the user selects a plugin command.

**Request fields**: `command` (the command `id`), `file`, `offset`, `file_len`, `selection_start`, `selection_end`, `selection_hex`, `arg`.

**Response**: `message`, optional `edits` (overwrite edits), optional `annotations`.

### 4. `transform` — `op: "transform_selection"`

Called when the user invokes "Transform Selection" from the plugin menu. The plugin receives the **raw selected bytes** and returns transformed bytes of the **same length**.

**Request fields**: `file`, `offset`, `length`, `bytes_hex`.

**Response**: `bytes_hex` (same length as input). Length mismatch is rejected by host.

### 5. `annotations` — `op: "get_annotations"`

Called to fetch annotations for a visible range (e.g., to draw comment markers in the hex grid).

**Request fields**: `file`, `start`, `end`.

**Response**: `annotations` array of `{offset, length, label, comment}`.

### 6. `annotations` — `op: "set_annotation"`

Called when the user adds/edits/deletes an annotation at a specific offset (e.g., pressing `;` in the comments plugin).

**Request fields**: `file`, `offset`, `comment` (empty string = delete).

**Response**: `message`, optional `annotations` (the new/updated annotation).

### 7. `analyze` — `op: "analyze"`

Called on demand (menu action) to analyze a range or whole file. Returns annotations + bookmarks.

**Request fields**: `file`, `file_len`, `offset`, `length`.

**Response**: `message`, `annotations`, `bookmarks`.

---

## Writing a Plugin (Python Example)

### Minimal Skeleton

```python
#!/usr/bin/env python3
import json
import sys

def respond(req_id, ok=True, **fields):
    msg = {"id": req_id, "ok": ok}
    msg.update(fields)
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def handle(req):
    req_id = req.get("id")
    op = req.get("op")

    if op == "hello":
        respond(req_id, ok=True, name="My Plugin", version="1.0.0",
                capabilities=["inspect", "commands"])
        return True

    if op == "shutdown":
        respond(req_id, ok=True)
        return False  # tells main loop to exit

    # ... handle other ops ...

    respond(req_id, ok=False, error=f"unsupported op: {op}")
    return True

def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as e:
            sys.stdout.write(json.dumps({"id": None, "ok": False, "error": str(e)}) + "\n")
            sys.stdout.flush()
            continue
        try:
            if not handle(req):
                break
        except Exception as e:
            respond(req.get("id"), ok=False, error=str(e))

if __name__ == "__main__":
    main()
```

### Directory Layout

```
plugins/
└── my-plugin/
    ├── plugin.toml
    └── main.py          # or any executable
```

**plugin.toml**:

```toml
id = "my-plugin"
name = "My Plugin"
version = "1.0.0"
description = "Demo plugin"
command = "python3"
args = ["{plugin_dir}/main.py"]

[capabilities]
inspect = true
commands = true
```

### Installing

1. Place the plugin directory under one of the search paths (e.g., `~/.local/share/hexforge/plugins/my-plugin/`).
2. Restart HexForge, or use the Plugin Manager dialog to reload.

---

## Request/Response Reference

### `hello`

**Host → Plugin**

```json
{"id": 1, "protocol": 1, "op": "hello"}
```

**Plugin → Host**

```json
{"id": 1, "ok": true, "name": "My Plugin", "version": "1.0.0", "capabilities": ["inspect", "commands"]}
```

The host sends `hello` immediately after spawning the plugin. The plugin **must** reply with its metadata and declared capabilities. The host uses this to enable/disable UI features.

---

### `shutdown`

**Host → Plugin**

```json
{"id": 2, "protocol": 1, "op": "shutdown"}
```

**Plugin → Host**

```json
{"id": 2, "ok": true}
```

Sent when the host wants the plugin to exit (e.g., on app quit or plugin disable). The plugin should clean up and exit its main loop.

---

### `inspect`

**Request**

```json
{
  "id": 3,
  "protocol": 1,
  "op": "inspect",
  "file": "/home/user/data.bin",
  "offset": 256,
  "file_len": 4096,
  "selection_start": 256,
  "selection_end": 271
}
```

**Response**

```json
{
  "id": 3,
  "ok": true,
  "fields": [
    {"label": "Current byte", "value": "0xFF"},
    {"label": "Selection size", "value": "16 bytes"}
  ]
}
```

---

### `list_commands`

**Request**

```json
{"id": 4, "protocol": 1, "op": "list_commands"}
```

**Response**

```json
{
  "id": 4,
  "ok": true,
  "commands": [
    {"id": "xor_ff", "name": "XOR selection with 0xFF", "description": "Invert all bits in selection"},
    {"id": "rot13", "name": "ROT13 selection", "description": "Apply ROT13 to ASCII selection"}
  ]
}
```

---

### `invoke_command`

**Request**

```json
{
  "id": 5,
  "protocol": 1,
  "op": "invoke_command",
  "command": "xor_ff",
  "file": "/home/user/data.bin",
  "offset": 256,
  "file_len": 4096,
  "selection_start": 256,
  "selection_end": 271,
  "selection_hex": "DEADBEEFCAFEBABE",
  "arg": null
}
```

**Response (with edits)**

```json
{
  "id": 5,
  "ok": true,
  "message": "XOR 0xFF applied",
  "edits": [
    {"offset": 256, "hex": "2152411035014541"}
  ],
  "annotations": []
}
```

**Response (error)**

```json
{"id": 5, "ok": false, "error": "select bytes first"}
```

---

### `transform_selection`

**Request**

```json
{
  "id": 6,
  "protocol": 1,
  "op": "transform_selection",
  "file": "/home/user/data.bin",
  "offset": 256,
  "length": 8,
  "bytes_hex": "DEADBEEFCAFEBABE"
}
```

**Response**

```json
{
  "id": 6,
  "ok": true,
  "bytes_hex": "2152411035014541"
}
```

The response `bytes_hex` **must decode to exactly `length` bytes**. The host validates this before applying.

---

### `get_annotations`

**Request**

```json
{
  "id": 7,
  "protocol": 1,
  "op": "get_annotations",
  "file": "/home/user/data.bin",
  "start": 0,
  "end": 4095
}
```

**Response**

```json
{
  "id": 7,
  "ok": true,
  "annotations": [
    {"offset": 256, "length": 4, "label": "magic", "comment": "PNG signature"},
    {"offset": 1024, "length": 1, "label": "flag", "comment": "config bit"}
  ]
}
```

---

### `set_annotation`

**Request (add/edit)**

```json
{
  "id": 8,
  "protocol": 1,
  "op": "set_annotation",
  "file": "/home/user/data.bin",
  "offset": 256,
  "comment": "PNG signature"
}
```

**Request (delete)**

```json
{
  "id": 9,
  "protocol": 1,
  "op": "set_annotation",
  "file": "/home/user/data.bin",
  "offset": 256,
  "comment": ""
}
```

**Response**

```json
{
  "id": 8,
  "ok": true,
  "message": "Comment set at 0x100",
  "annotations": [
    {"offset": 256, "length": 1, "label": "PNG signature", "comment": "PNG signature"}
  ]
}
```

---

### `analyze`

**Request**

```json
{
  "id": 10,
  "protocol": 1,
  "op": "analyze",
  "file": "/home/user/data.bin",
  "file_len": 4096,
  "offset": 0,
  "length": 4096
}
```

**Response**

```json
{
  "id": 10,
  "ok": true,
  "message": "Found 3 markers",
  "annotations": [
    {"offset": 0, "length": 8, "label": "header", "comment": "ELF magic"},
    {"offset": 512, "length": 4, "label": "section", "comment": ".text"}
  ],
  "bookmarks": [0, 512, 1024]
}
```

---

## Best Practices

1. **Always respond to `hello`** — the host waits for it before enabling the plugin.
2. **Handle `shutdown`** — clean up temp files, close DB connections, then exit.
3. **Validate inputs** — check `selection_hex` length, offset bounds, etc. Return `ok: false` with a clear `error` message.
4. **Keep responses fast** — the host has a 5 s timeout. For long operations, consider spawning a background thread and returning a "started" response, then using a follow-up command to fetch results. (Current protocol is synchronous; async patterns are up to the plugin author.)
5. **Use `ensure_ascii=False`** in `json.dumps` to preserve Unicode in comments.
6. **Flush stdout** after every response line.
7. **Ignore unknown fields** in requests — the protocol may grow.
8. **Return `ok: false` for unsupported ops** — don't crash.
9. **Test with the provided test harness** — the `plugin.rs` test module includes a `process_hello_and_inspect` test you can adapt.

---

## Debugging Plugins

### Run the Plugin Manually

```bash
cd ~/.local/share/hexforge/plugins/my-plugin
echo '{"id":1,"protocol":1,"op":"hello"}' | python3 main.py
```

You should see a JSON response on stdout.

### Enable Host Debug Logging

The host prints plugin stderr to its own stderr only if you **don't** redirect it to `Stdio::null()` (currently it does). To see plugin stdout/stderr during development, temporarily change `plugin.rs` line 558:

```rust
cmd.stderr(Stdio::inherit());  // instead of Stdio::null()
```

Then run HexForge from a terminal:

```bash
cargo run -p hexforge --bin hexforge
```

### Common Errors

| Symptom | Cause |
|---------|-------|
| Plugin never appears | `plugin.toml` missing, invalid `id`, or not in search dirs. |
| "plugin timed out" | Plugin didn't respond within 5 s (blocking I/O, infinite loop). |
| "plugin closed stdout" | Plugin crashed or exited early. |
| Edits not applied | `transform_selection` returned wrong length; `invoke_command` edits have invalid offsets. |
| Annotations not shown | Offsets outside requested `start`..`end` range; `length` < 1. |

---

## Example Plugins in the Repository

| Plugin | Capabilities | Description |
|--------|--------------|-------------|
| `xor` | transform, commands, inspect | XOR selection with 0xFF. |
| `comments` | inspect, commands, annotations, analyze | Per-byte comment column with `;` keybinding (rebindable in Settings → Keybindings). |
| `file-header` | inspect, commands | Displays PE/ELF header info. |

Inspect their source under `plugins/` for real-world patterns.

---

## Versioning & Compatibility

- **Protocol version** is currently `1` (`PROTOCOL_VERSION` constant).
- The host sends `protocol: 1` in every request.
- Plugins should ignore unknown request fields and unknown ops (reply `ok: false, error: "unsupported op: ..."`).
- Breaking protocol changes will increment `PROTOCOL_VERSION`; the host will negotiate on `hello`.

---

## License

Plugins are independent works. The HexForge plugin protocol is MIT/Apache-2.0 licensed. You may license your plugin however you wish.
