//! Plugin host for HexForge: manifest discovery, JSON line protocol, async process management.
//!
//! This module implements the out-of-process plugin system. Plugins are separate executables
//! (scripts, binaries) that communicate with the host via newline-delimited JSON over stdin/stdout.
//! The host spawns plugin processes on worker threads and polls responses via `glib::timeout_add_local`.
//!
//! # Protocol Overview
//!
//! - **Transport**: One JSON object per line on stdin/stdout, UTF-8 encoded.
//! - **Request/Response**: Host sends requests with `id` and `op`; plugin replies with same `id`.
//! - **Timeout**: 5 seconds (host kills plugin on timeout).
//! - **Protocol Version**: Sent as `protocol` field in every request (currently 1).
//!
//! # Capabilities
//!
//! Plugins declare capabilities in their manifest:
//! - `inspect` — Show custom fields in the inspector sidebar for the caret/selection.
//! - `commands` — Contribute user-invokable commands to the plugin menu.
//! - `transform` — Transform a byte selection (overwrite-only, same length).
//! - `annotations` — Provide per-byte annotations (comments, labels, bookmarks) for a range.
//! - `analyze` — Run whole-file or range analysis, return annotations + bookmarks.
//!
//! # Plugin Discovery
//!
//! Plugins are discovered from (in order):
//! 1. `$HEXFORGE_PLUGIN_PATH` (colon-separated)
//! 2. `$XDG_DATA_HOME/hexforge/plugins` (default `~/.local/share/hexforge/plugins`)
//! 3. `./plugins` (dev convenience, relative to binary)
//!
//! Each subdirectory containing a `plugin.toml` is one plugin. The first discovered `id` wins.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Current JSON protocol version sent in every request.
pub const PROTOCOL_VERSION: u64 = 1;
/// Request timeout in milliseconds; host kills plugin if no response within this window.
const PLUGIN_RESPONSE_TIMEOUT_MS: u64 = 5000;

/// Manifest parsed from a plugin's `plugin.toml`.
///
/// Contains identity, command invocation details, declared capabilities, and filesystem paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginManifest {
    /// Unique plugin identifier (lowercase, digits, '-', '_').
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Plugin version string.
    pub version: String,
    /// Short description.
    pub description: String,
    /// Executable to run (e.g., "python3").
    pub command: String,
    /// Arguments; `{plugin_dir}` is replaced with the plugin directory path.
    pub args: Vec<String>,
    /// Declared capabilities (sorted, deduplicated).
    pub capabilities: Vec<String>,
    /// Plugin directory (parent of `plugin.toml`, canonicalized).
    pub dir: PathBuf,
    /// Path to the manifest file itself (canonicalized).
    pub manifest_path: PathBuf,
}

impl PluginManifest {
    /// Returns true if the plugin declares the given capability.
    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

/// Descriptor for a user-invokable plugin command (returned by `list_commands`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginCommandInfo {
    /// Stable command identifier (used in `invoke_command`).
    pub id: String,
    /// Display name for menus.
    pub name: String,
    /// Short description shown in tooltips/menus.
    pub description: String,
}

/// A single inspector field shown in the sidebar (for `inspect` capability).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectorField {
    /// Field label.
    pub label: String,
    /// Field value (both are plain strings).
    pub value: String,
}

/// An overwrite edit proposed by a plugin (validated by host before applying).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginEdit {
    /// File offset (bytes from start).
    pub offset: u64,
    /// Replacement bytes (must be non-empty).
    pub bytes: Vec<u8>,
}

/// An annotation attached to a byte range (comments, labels, bookmarks).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginAnnotation {
    /// Start offset (inclusive).
    pub offset: u64,
    /// Length in bytes (>= 1).
    pub length: u64,
    /// Short label (e.g., shown in gutter).
    pub label: String,
    /// Full comment text.
    pub comment: String,
}

/// Result of `invoke_command` or `set_annotation`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInvocationResult {
    /// Human-readable status message.
    pub message: String,
    /// Overwrite edits to apply (bounds-checked by host).
    pub edits: Vec<PluginEdit>,
    /// New/updated annotations.
    pub annotations: Vec<PluginAnnotation>,
    /// Bookmark offsets (for navigation).
    pub bookmarks: Vec<u64>,
}

/// Result of `analyze` operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginAnalyzeResult {
    /// Summary message.
    pub message: String,
    /// Annotations covering the analyzed range.
    pub annotations: Vec<PluginAnnotation>,
    /// Bookmark offsets.
    pub bookmarks: Vec<u64>,
}

/// User plugin settings (persisted): list of disabled plugin IDs.
#[derive(Clone, Debug, Default)]
pub struct PluginSettings {
    /// Plugin IDs that are disabled.
    pub disabled: Vec<String>,
}

impl PluginSettings {
    /// Returns true if the given plugin ID is not in the disabled list.
    pub fn is_enabled(&self, id: &str) -> bool {
        !self.disabled.iter().any(|d| d == id)
    }
}

// ---- minimal JSON (no external deps) ----

/// A minimal JSON value type (no external dependencies).
///
/// Supports null, bool, integer numbers (i64), strings, arrays, and objects.
/// Used for the plugin request/response protocol.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    /// JSON null.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// JSON number (integer only; protocol does not use floats).
    Number(i64),
    /// JSON string.
    String(String),
    /// JSON array.
    Array(Vec<JsonValue>),
    /// JSON object (ordered map for deterministic serialization).
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    /// Returns the inner object map if this is an Object.
    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            JsonValue::Object(m) => Some(m),
            _ => None,
        }
    }
    /// Returns the inner array if this is an Array.
    pub fn as_array(&self) -> Option<&Vec<JsonValue>> {
        match self {
            JsonValue::Array(v) => Some(v),
            _ => None,
        }
    }
    /// Returns the inner string if this is a String.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::String(s) => Some(s),
            _ => None,
        }
    }
    /// Returns the number as u64 if this is a non-negative Number.
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            JsonValue::Number(n) if *n >= 0 => Some(*n as u64),
            _ => None,
        }
    }
    /// Returns the boolean if this is a Bool.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }
    /// Gets a field from an Object.
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object().and_then(|m| m.get(key))
    }
    /// Gets a field as &str (Object -> String).
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_str())
    }
    /// Gets a field as u64 (Object -> non-negative Number).
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(|v| v.as_u64())
    }
    /// Gets a field as bool (Object -> Bool).
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(|v| v.as_bool())
    }
    /// Gets a field as &[JsonValue] (Object -> Array).
    pub fn get_array(&self, key: &str) -> Option<&Vec<JsonValue>> {
        self.get(key).and_then(|v| v.as_array())
    }
}

/// Escapes a string for JSON string literal (quotes, backslashes, control chars, Unicode).
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < '\u{20}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Wraps a string as a JsonValue::String.
pub fn json_string(s: &str) -> JsonValue {
    JsonValue::String(s.to_string())
}

/// Constructs a JsonValue::Object from key-value pairs.
pub fn json_obj(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
    let mut m = BTreeMap::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    JsonValue::Object(m)
}

/// Serializes a JsonValue to a compact JSON string (no whitespace).
pub fn json_serialize(v: &JsonValue) -> String {
    match v {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => json_escape(s),
        JsonValue::Array(items) => {
            let mut out = String::from("[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 { out.push(','); }
                out.push_str(&json_serialize(item));
            }
            out.push(']');
            out
        }
        JsonValue::Object(map) => {
            let mut out = String::from("{");
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 { out.push(','); }
                out.push_str(&json_escape(k));
                out.push(':');
                out.push_str(&json_serialize(val));
            }
            out.push('}');
            out
        }
    }
}

/// Parses a JSON string into a JsonValue.
///
/// Returns an error if the input is not valid JSON or has trailing non-whitespace.
pub fn json_parse(input: &str) -> Result<JsonValue, String> {
    let mut p = JsonParser::new(input);
    let v = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.chars.len() {
        return Err(format!("trailing JSON at byte {}", p.pos));
    }
    Ok(v)
}

struct JsonParser {
    chars: Vec<char>,
    pos: usize,
}

impl JsonParser {
    fn new(input: &str) -> Self {
        Self { chars: input.chars().collect(), pos: 0 }
    }
    fn skip_ws(&mut self) {
        while self.pos < self.chars.len() && self.chars[self.pos].is_whitespace() {
            self.pos += 1;
        }
    }
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }
    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        match self.peek() {
            Some('"') => self.parse_string().map(JsonValue::String),
            Some('{') => self.parse_object(),
            Some('[') => self.parse_array(),
            Some('t') => self.parse_literal("true", JsonValue::Bool(true)),
            Some('f') => self.parse_literal("false", JsonValue::Bool(false)),
            Some('n') => self.parse_literal("null", JsonValue::Null),
            Some('-') | Some('0'..='9') => self.parse_number(),
            Some(c) => Err(format!("unexpected char '{c}' in JSON")),
            None => Err("unexpected end of JSON".to_string()),
        }
    }
    fn parse_literal(&mut self, lit: &str, value: JsonValue) -> Result<JsonValue, String> {
        for expected in lit.chars() {
            match self.next() {
                Some(c) if c == expected => {}
                _ => return Err(format!("invalid JSON literal {lit}")),
            }
        }
        Ok(value)
    }
    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some('-') { self.pos += 1; }
        while matches!(self.peek(), Some('0'..='9')) { self.pos += 1; }
        // For simplicity we only support integer numbers in the protocol.
        let s: String = self.chars[start..self.pos].iter().collect();
        let n: i64 = s.parse().map_err(|_| format!("invalid JSON number '{s}'"))?;
        Ok(JsonValue::Number(n))
    }
    fn parse_string(&mut self) -> Result<String, String> {
        if self.next() != Some('"') { return Err("expected string".to_string()); }
        let mut out = String::new();
        loop {
            let c = self.next().ok_or_else(|| "unterminated string".to_string())?;
            match c {
                '"' => break,
                '\\' => {
                    let e = self.next().ok_or_else(|| "unterminated escape".to_string())?;
                    match e {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let mut code: u32 = 0;
                            for _ in 0..4 {
                                let h = self.next().ok_or_else(|| "bad unicode escape".to_string())?;
                                code = code * 16 + h.to_digit(16).ok_or_else(|| "bad unicode escape".to_string())?;
                            }
                            if let Some(ch) = char::from_u32(code) { out.push(ch); }
                            else { return Err("invalid unicode scalar".to_string()); }
                        }
                        _ => return Err(format!("unsupported escape \\{e}")),
                    }
                }
                other => out.push(other),
            }
        }
        Ok(out)
    }
    fn parse_array(&mut self) -> Result<JsonValue, String> {
        if self.next() != Some('[') { return Err("expected [".to_string()); }
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') { self.pos += 1; return Ok(JsonValue::Array(items)); }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.next() {
                Some(',') => {}
                Some(']') => break,
                _ => return Err("expected , or ]".to_string()),
            }
        }
        Ok(JsonValue::Array(items))
    }
    fn parse_object(&mut self) -> Result<JsonValue, String> {
        if self.next() != Some('{') { return Err("expected {".to_string()); }
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some('}') { self.pos += 1; return Ok(JsonValue::Object(map)); }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next() != Some(':') { return Err("expected :".to_string()); }
            let value = self.parse_value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.next() {
                Some(',') => {}
                Some('}') => break,
                _ => return Err("expected , or }".to_string()),
            }
        }
        Ok(JsonValue::Object(map))
    }
}

// ---- minimal TOML manifest parser (subset) ----

/// Internal TOML table representation (subset used for plugin.toml).
#[derive(Clone, Debug, Default)]
struct TomlTable {
    values: BTreeMap<String, TomlValue>,
}

/// Internal TOML value representation (subset).
#[derive(Clone, Debug)]
enum TomlValue {
    String(String),
    Bool(bool),
    Array(Vec<String>),
}

impl TomlTable {
    /// Gets a string value from the table.
    fn get_string(&self, key: &str) -> Option<&str> {
        match self.values.get(key) {
            Some(TomlValue::String(s)) => Some(s),
            _ => None,
        }
    }
    /// Gets an array value from the table.
    fn get_array(&self, key: &str) -> Option<&Vec<String>> {
        match self.values.get(key) {
            Some(TomlValue::Array(v)) => Some(v),
            _ => None,
        }
    }
}

/// Parses a subset of TOML (sections, key=value, strings, bools, string arrays).
///
/// Returns a map of section name -> table. The root section has empty string key.
fn parse_toml_subset(input: &str) -> Result<BTreeMap<String, TomlTable>, String> {
    let mut sections: BTreeMap<String, TomlTable> = BTreeMap::new();
    let mut current = String::new();
    sections.entry(current.clone()).or_default();
    for (line_no, raw) in input.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current = line[1..line.len() - 1].trim().to_string();
            if current.is_empty() {
                return Err(format!("toml line {}: empty section", line_no + 1));
            }
            sections.entry(current.clone()).or_default();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("toml line {}: expected key = value", line_no + 1));
        };
        let key = key.trim().to_string();
        let value = value.trim();
        let parsed = parse_toml_value(value).map_err(|e| format!("toml line {}: {e}", line_no + 1))?;
        sections.entry(current.clone()).or_default().values.insert(key, parsed);
    }
    Ok(sections)
}

/// Parses a single TOML value (string, bool, or array of strings).
fn parse_toml_value(value: &str) -> Result<TomlValue, String> {
    if value == "true" {
        return Ok(TomlValue::Bool(true));
    }
    if value == "false" {
        return Ok(TomlValue::Bool(false));
    }
    if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
        return Ok(TomlValue::String(parse_toml_string(&value[1..value.len() - 1])?));
    }
    if value.starts_with('[') && value.ends_with(']') {
        let inner = value[1..value.len() - 1].trim();
        if inner.is_empty() {
            return Ok(TomlValue::Array(Vec::new()));
        }
        let mut items = Vec::new();
        for part in split_toml_array(inner) {
            let part = part.trim();
            if part.starts_with('"') && part.ends_with('"') && part.len() >= 2 {
                items.push(parse_toml_string(&part[1..part.len() - 1])?);
            } else {
                return Err(format!("unsupported array item: {part}"));
            }
        }
        return Ok(TomlValue::Array(items));
    }
    Err(format!("unsupported TOML value: {value}"))
}

/// Splits a TOML array inner string by commas, respecting quoted strings and escapes.
fn split_toml_array(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let mut escape = false;
    for ch in inner.chars() {
        if in_string {
            current.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                current.push(ch);
            }
            ',' => {
                out.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

/// Unescapes a TOML string (handles \", \\, \n, \r, \t).
fn parse_toml_string(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(e) = chars.next() else { return Err("unterminated escape".to_string()); };
            match e {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                _ => return Err(format!("unsupported escape \\{e}")),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

/// Parses a `plugin.toml` file into a `PluginManifest`.
///
/// Reads the file, parses the TOML subset, validates the `id`, merges capabilities
/// from both the inline array and the `[capabilities]` table, canonicalizes paths.
pub fn parse_plugin_manifest(path: &Path) -> Result<PluginManifest, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let sections = parse_toml_subset(&text)?;
    let root = sections.get("").cloned().unwrap_or_default();
    let caps = sections.get("capabilities").cloned().unwrap_or_default();
    let id = root.get_string("id").ok_or("manifest missing id")?.to_string();
    if !is_valid_plugin_id(&id) {
        return Err(format!("invalid plugin id '{id}' (use lowercase letters, digits, '-', '_')"));
    }
    let name = root.get_string("name").unwrap_or(&id).to_string();
    let version = root.get_string("version").unwrap_or("0.0.0").to_string();
    let description = root.get_string("description").unwrap_or("").to_string();
    let command = root.get_string("command").ok_or("manifest missing command")?.to_string();
    let args = root.get_array("args").cloned().unwrap_or_default();
    let mut capabilities = Vec::new();
    // capabilities can be declared as `capabilities = ["inspect","commands"]` in root
    // or as [capabilities] table with `inspect = true`.
    if let Some(list) = root.get_array("capabilities") {
        capabilities.extend(list.iter().cloned());
    }
    for (k, v) in &caps.values {
        let enabled = match v {
            TomlValue::Bool(b) => *b,
            TomlValue::String(s) => !s.is_empty(),
            TomlValue::Array(a) => !a.is_empty(),
        };
        if enabled {
            capabilities.push(k.clone());
        }
    }
    capabilities.sort();
    capabilities.dedup();
    let dir = path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let dir = dir.canonicalize().unwrap_or(dir);
    let manifest_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    Ok(PluginManifest {
        id,
        name,
        version,
        description,
        command,
        args,
        capabilities,
        dir,
        manifest_path,
    })
}

/// Validates a plugin ID: non-empty, only lowercase ASCII letters, digits, '-', '_'.
fn is_valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

// ---- process host ----

/// A running plugin process with stdin/stdout channels and request/response logic.
///
/// Spawned on demand by `PluginHandle::call`. Manages a background thread reading
/// stdout lines into an mpsc channel. Requests are sent with incrementing IDs;
/// responses are matched by ID. Timeouts kill the child process.
pub struct PluginProcess {
    child: Child,
    stdin: ChildStdin,
    stdout_lines: std::sync::mpsc::Receiver<io::Result<String>>,
    next_id: u64,
}

impl PluginProcess {
    /// Spawns the plugin process as described by the manifest.
    ///
    /// Replaces `{plugin_dir}` in args with the manifest's directory. Sets up
    /// piped stdin/stdout; stderr is discarded. Starts a background reader thread.
    pub fn spawn(manifest: &PluginManifest) -> Result<Self, String> {
        let mut cmd = Command::new(&manifest.command);
        let args: Vec<OsString> = manifest
            .args
            .iter()
            .map(|a| OsString::from(a.replace("{plugin_dir}", &manifest.dir.to_string_lossy())))
            .collect();
        cmd.args(&args);
        cmd.current_dir(&manifest.dir);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| format!("spawn {}: {e}", manifest.command))?;
        let stdin = child.stdin.take().ok_or("plugin stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("plugin stdout unavailable")?;
        let (tx, rx) = std::sync::mpsc::channel::<io::Result<String>>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            stdout_lines: rx,
            next_id: 1,
        })
    }

    /// Sends a request and waits for the matching response (with timeout).
    ///
    /// Injects `id` and `protocol` fields into the request object. Serializes to
    /// a single JSON line, writes to stdin, then polls the stdout channel until
    /// a response with the same ID arrives or the timeout expires. On timeout or
    /// disconnect, kills the child and returns an error.
    fn call(&mut self, mut request: JsonValue, timeout: Duration) -> Result<JsonValue, String> {
        let id = self.next_id;
        self.next_id += 1;
        if let JsonValue::Object(ref mut map) = request {
            map.insert("id".to_string(), JsonValue::Number(id as i64));
            map.insert("protocol".to_string(), JsonValue::Number(PROTOCOL_VERSION as i64));
        }
        let mut line = json_serialize(&request);
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("write to plugin: {e}"))?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err("plugin timed out".to_string());
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.stdout_lines.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let value = json_parse(line)?;
                    if value.get_u64("id") == Some(id) {
                        return Ok(value);
                    }
                    // Ignore unsolicited / mismatched messages.
                }
                Ok(Err(e)) => return Err(format!("read from plugin: {e}")),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Err("plugin timed out".to_string());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("plugin closed stdout".to_string());
                }
            }
        }
    }

}

impl Drop for PluginProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Extracts an error message from a plugin response if `ok: false`.
fn response_error(resp: &JsonValue) -> Option<String> {
    if resp.get_bool("ok") == Some(false) {
        return Some(resp.get_str("error").unwrap_or("plugin error").to_string());
    }
    None
}

/// Parses a hex string (upper/lower case, optional whitespace) into bytes.
///
/// Expects an even number of hex digits. Returns error on odd length or invalid chars.
fn parse_hex_bytes(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chars = s.trim().chars().filter(|c| !c.is_whitespace());
    while let Some(hi) = chars.next() {
        let Some(lo) = chars.next() else { return Err("odd hex length".to_string()); };
        let hi = hi.to_digit(16).ok_or("invalid hex")? as u8;
        let lo = lo.to_digit(16).ok_or("invalid hex")? as u8;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

/// Encodes bytes as uppercase hex string (no whitespace, no prefix).
fn encode_hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Parses `edits` array from a response (invoke_command, transform_selection).
///
/// Each edit must have `offset` (u64) and `hex` (hex string). Empty byte arrays are skipped.
fn parse_edits(resp: &JsonValue) -> Result<Vec<PluginEdit>, String> {
    let Some(items) = resp.get_array("edits") else { return Ok(Vec::new()); };
    let mut out = Vec::new();
    for item in items {
        let offset = item.get_u64("offset").ok_or("edit missing offset")?;
        let hex = item.get_str("hex").ok_or("edit missing hex")?;
        let bytes = parse_hex_bytes(hex)?;
        if bytes.is_empty() {
            continue;
        }
        out.push(PluginEdit { offset, bytes });
    }
    Ok(out)
}

/// Parses `annotations` array from a response.
///
/// Each annotation has `offset` (u64), optional `length` (default 1, min 1),
/// optional `label` and `comment` strings.
fn parse_annotations(resp: &JsonValue) -> Vec<PluginAnnotation> {
    resp.get_array("annotations")
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let offset = v.get_u64("offset")?;
            let length = v.get_u64("length").unwrap_or(1).max(1);
            let label = sanitize_for_gtk(v.get_str("label").unwrap_or(""));
            let comment = sanitize_for_gtk(v.get_str("comment").unwrap_or(""));
            Some(PluginAnnotation { offset, length, label, comment })
        })
        .collect()
}

/// Parses a `u64` array from a response by key (e.g., "bookmarks").
fn parse_u64_list(resp: &JsonValue, key: &str) -> Vec<u64> {
    resp.get_array(key)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64())
        .collect()
}

/// Sanitize a string for GTK by removing interior null bytes.
fn sanitize_for_gtk(s: &str) -> String {
    s.replace('\0', "\\0")
}

/// Parses an array of `InspectorField` from an `inspect` response.
fn parse_fields(resp: &JsonValue) -> Vec<InspectorField> {
    resp.get_array("fields")
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let label = v.get_str("label")?.to_string();
            let value = v.get_str("value")?.to_string();
            Some(InspectorField {
                label: sanitize_for_gtk(&label),
                value: sanitize_for_gtk(&value),
            })
        })
        .collect()
}

/// Parses an array of `PluginCommandInfo` from a `list_commands` response.
fn parse_commands(resp: &JsonValue) -> Vec<PluginCommandInfo> {
    resp.get_array("commands")
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let id = v.get_str("id")?.to_string();
            let name = v.get_str("name")?.to_string();
            let description = v.get_str("description")?.to_string();
            Some(PluginCommandInfo {
                id: sanitize_for_gtk(&id),
                name: sanitize_for_gtk(&name),
                description: sanitize_for_gtk(&description),
            })
        })
        .collect()
}

/// Parses an `invoke_command` or `set_annotation` response.
///
/// Checks `ok: false` first, then extracts message, edits, annotations, bookmarks.
fn parse_invocation(resp: &JsonValue) -> Result<PluginInvocationResult, String> {
    if let Some(err) = response_error(resp) {
        return Err(err);
    }
    Ok(PluginInvocationResult {
        message: sanitize_for_gtk(resp.get_str("message").unwrap_or("ok")),
        edits: parse_edits(resp)?,
        annotations: parse_annotations(resp),
        bookmarks: parse_u64_list(resp, "bookmarks"),
    })
}

/// Context passed to `invoke_command` — all selection/file state the plugin might need.
pub struct PluginCommandContext<'a> {
    /// The command ID being invoked.
    pub command: &'a str,
    /// Path to the current file (if any).
    pub file: Option<&'a Path>,
    /// Current caret offset.
    pub offset: u64,
    /// File length in bytes.
    pub file_len: u64,
    /// Current selection as (start, end) inclusive (if any).
    pub selection: Option<(u64, u64)>,
    /// Selected bytes (if selection exists).
    pub selection_bytes: Option<&'a [u8]>,
    /// User-provided argument string (for commands that take one).
    pub arg: Option<&'a str>,
}

/// Parses an `analyze` response.
fn parse_analyze(resp: &JsonValue) -> Result<PluginAnalyzeResult, String> {
    if let Some(err) = response_error(resp) {
        return Err(err);
    }
    Ok(PluginAnalyzeResult {
        message: sanitize_for_gtk(resp.get_str("message").unwrap_or("ok")),
        annotations: parse_annotations(resp),
        bookmarks: parse_u64_list(resp, "bookmarks"),
    })
}

// ---- manager ----

/// A handle to a discovered plugin (manifest + enabled state + lazy process).
///
/// The process is spawned on first use and cached in an `Arc<Mutex<Option<...>>>`.
/// On error, the process is dropped so the next call retries a fresh spawn.
#[derive(Clone)]
pub struct PluginHandle {
    /// The parsed manifest.
    pub manifest: PluginManifest,
    /// Whether the plugin is enabled (user setting).
    pub enabled: bool,
    process: Arc<Mutex<Option<PluginProcess>>>,
}

impl PluginHandle {
    fn new(manifest: PluginManifest, enabled: bool) -> Self {
        Self {
            manifest,
            enabled,
            process: Arc::new(Mutex::new(None)),
        }
    }

    /// Sends a request to the plugin, spawning the process if needed.
    ///
    /// Acquires the process mutex, spawns on first call, sends request with
    /// the standard 5s timeout. On error, resets the process slot to None.
    fn call(&self, request: JsonValue) -> Result<JsonValue, String> {
        let mut guard = self
            .process
            .lock()
            .map_err(|_| "plugin lock poisoned".to_string())?;
        if guard.is_none() {
            *guard = Some(PluginProcess::spawn(&self.manifest)?);
        }
        let result = guard
            .as_mut()
            .expect("just spawned")
            .call(request, Duration::from_millis(PLUGIN_RESPONSE_TIMEOUT_MS));
        if result.is_err() {
            // Reset broken process so next call retries.
            *guard = None;
        }
        result
    }

    /// Calls the plugin's `inspect` op and returns parsed fields.
    ///
    /// Request includes file path, caret offset, file length, and selection range.
    pub fn inspect(
        &self,
        file: Option<&Path>,
        offset: u64,
        file_len: u64,
        selection: Option<(u64, u64)>,
    ) -> Result<Vec<InspectorField>, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("inspect")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("offset", JsonValue::Number(offset as i64)),
            ("file_len", JsonValue::Number(file_len as i64)),
            ("selection_start", selection.map(|(a, _)| JsonValue::Number(a as i64)).unwrap_or(JsonValue::Null)),
            ("selection_end", selection.map(|(_, b)| JsonValue::Number(b as i64)).unwrap_or(JsonValue::Null)),
        ]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        Ok(parse_fields(&resp))
    }

    /// Calls the plugin's `list_commands` op.
    pub fn list_commands(&self) -> Result<Vec<PluginCommandInfo>, String> {
        let resp = self.call(json_obj(vec![("op", json_string("list_commands"))]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        Ok(parse_commands(&resp))
    }

    /// Calls the plugin's `invoke_command` op with full context.
    pub fn invoke_command(
        &self,
        ctx: PluginCommandContext<'_>,
    ) -> Result<PluginInvocationResult, String> {
        let mut pairs = vec![
            ("op", json_string("invoke_command")),
            ("command", json_string(ctx.command)),
        ];
        if let Some(f) = ctx.file {
            pairs.push(("file", json_string(&f.to_string_lossy())));
        } else {
            pairs.push(("file", JsonValue::Null));
        }
        pairs.push(("offset", JsonValue::Number(ctx.offset as i64)));
        pairs.push(("file_len", JsonValue::Number(ctx.file_len as i64)));
        if let Some((start, end)) = ctx.selection {
            pairs.push(("selection_start", JsonValue::Number(start as i64)));
            pairs.push(("selection_end", JsonValue::Number(end as i64)));
        }
        if let Some(bytes) = ctx.selection_bytes {
            pairs.push(("selection_hex", json_string(&encode_hex_bytes(bytes))));
        }
        if let Some(arg) = ctx.arg {
            pairs.push(("arg", json_string(arg)));
        }
        let resp = self.call(json_obj(pairs))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        parse_invocation(&resp)
    }

    /// Calls the plugin's `transform_selection` op (for `transform` capability).
    ///
    /// Sends the selected bytes as hex; expects transformed bytes of the same length as hex.
    /// Host validates length match before applying.
    pub fn transform_selection(
        &self,
        file: Option<&Path>,
        offset: u64,
        bytes: &[u8],
    ) -> Result<Vec<u8>, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("transform_selection")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("offset", JsonValue::Number(offset as i64)),
            ("length", JsonValue::Number(bytes.len() as i64)),
            ("bytes_hex", json_string(&encode_hex_bytes(bytes))),
        ]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        let hex = resp.get_str("bytes_hex").ok_or("transform missing bytes_hex")?;
        parse_hex_bytes(hex)
    }

    /// Calls the plugin's `analyze` op (for `analyze` capability).
    ///
    /// Requests analysis of a range (offset, length) of the file.
    /// Returns annotations and bookmarks.
    pub fn analyze(
        &self,
        file: Option<&Path>,
        file_len: u64,
        offset: u64,
        length: u64,
    ) -> Result<PluginAnalyzeResult, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("analyze")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("file_len", JsonValue::Number(file_len as i64)),
            ("offset", JsonValue::Number(offset as i64)),
            ("length", JsonValue::Number(length as i64)),
        ]))?;
        parse_analyze(&resp)
    }

    /// Calls the plugin's `get_annotations` op (for `annotations` capability).
    ///
    /// Fetches annotations for the range [start, end] inclusive.
    pub fn get_annotations(
        &self,
        file: Option<&Path>,
        start: u64,
        end: u64,
    ) -> Result<Vec<PluginAnnotation>, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("get_annotations")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("start", JsonValue::Number(start as i64)),
            ("end", JsonValue::Number(end as i64)),
        ]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        Ok(parse_annotations(&resp))
    }

    /// Calls the plugin's `set_annotation` op (for `annotations` capability).
    ///
    /// Adds, updates, or deletes (empty comment) an annotation at a specific offset.
    pub fn set_annotation(
        &self,
        file: Option<&Path>,
        offset: u64,
        comment: &str,
    ) -> Result<PluginInvocationResult, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("set_annotation")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("offset", JsonValue::Number(offset as i64)),
            ("comment", json_string(comment)),
        ]))?;
        parse_invocation(&resp)
    }
}

/// Manages the collection of discovered plugins.
///
/// Created once at startup via `discover()`. Provides filtered iterators
/// for enabled plugins and capability-based lookups.
#[derive(Clone)]
pub struct PluginManager {
    /// All discovered plugins (enabled + disabled).
    pub plugins: Vec<PluginHandle>,
}

impl PluginManager {
    /// Creates an empty manager.
    pub fn new() -> Self {
        Self { plugins: Vec::new() }
    }

    /// Discovers plugins from all search directories.
    ///
    /// Scans each directory in `plugin_search_dirs()` for subdirectories
    /// containing `plugin.toml`. Parses manifests, deduplicates by `id`
    /// (first discovered wins), applies disabled list from settings.
    pub fn discover(settings: &PluginSettings) -> Self {
        let mut manager = Self::new();
        let mut seen = std::collections::BTreeSet::new();
        for dir in plugin_search_dirs() {
            let Ok(entries) = fs::read_dir(&dir) else { continue; };
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.path());
            for entry in entries {
                let path = entry.path();
                let manifest_path = if path.is_dir() {
                    path.join("plugin.toml")
                } else if path.file_name().and_then(|n| n.to_str()) == Some("plugin.toml") {
                    path.clone()
                } else {
                    continue;
                };
                if !manifest_path.is_file() {
                    continue;
                }
                match parse_plugin_manifest(&manifest_path) {
                    Ok(manifest) => {
                        if !seen.insert(manifest.id.clone()) {
                            continue; // first discovered wins
                        }
                        let enabled = settings.is_enabled(&manifest.id);
                        manager.plugins.push(PluginHandle::new(manifest, enabled));
                    }
                    Err(err) => {
                        eprintln!("hexforge: ignoring plugin manifest {}: {err}", manifest_path.display());
                    }
                }
            }
        }
        manager
    }

    /// Returns an iterator over enabled plugins.
    pub fn enabled_plugins(&self) -> impl Iterator<Item = &PluginHandle> {
        self.plugins.iter().filter(|p| p.enabled)
    }

    /// Returns all enabled plugins that declare the given capability.
    pub fn enabled_with_capability(&self, cap: &str) -> Vec<PluginHandle> {
        self.plugins
            .iter()
            .filter(|p| p.enabled && p.manifest.has_capability(cap))
            .cloned()
            .collect()
    }

    /// Returns true if any enabled plugin has the `annotations` capability.
    pub fn has_enabled_annotation_plugin(&self) -> bool {
        self.enabled_plugins().any(|p| p.manifest.has_capability("annotations"))
    }

    /// Enables or disables a plugin by ID (runtime toggle; persists via settings).
    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        for p in &mut self.plugins {
            if p.manifest.id == id {
                p.enabled = enabled;
            }
        }
    }
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the list of directories searched for plugins (in priority order).
///
/// 1. `$HEXFORGE_PLUGIN_PATH` (colon-separated, like PATH).
/// 2. `$XDG_DATA_HOME/hexforge/plugins` (or `~/.local/share/hexforge/plugins`).
/// 3. `./plugins` (relative to current working directory, for development).
pub fn plugin_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = std::env::var_os("HEXFORGE_PLUGIN_PATH") {
        for part in std::env::split_paths(&path) {
            if !part.as_os_str().is_empty() {
                dirs.push(part);
            }
        }
    }
    if let Some(base) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))
    }) {
        dirs.push(base.join("hexforge").join("plugins"));
    }
    // Dev/local convenience.
    dirs.push(PathBuf::from("plugins"));
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("hexforge_plugin_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn json_round_trip_object() {
        let v = json_obj(vec![
            ("id", JsonValue::Number(1)),
            ("op", json_string("hello")),
            ("ok", JsonValue::Bool(true)),
            ("name", json_string("x\"y")),
        ]);
        let s = json_serialize(&v);
        let parsed = json_parse(&s).unwrap();
        assert_eq!(parsed.get_u64("id"), Some(1));
        assert_eq!(parsed.get_str("op"), Some("hello"));
        assert_eq!(parsed.get_bool("ok"), Some(true));
        assert_eq!(parsed.get_str("name"), Some("x\"y"));
    }

    #[test]
    fn json_parses_array_and_nested() {
        let v = json_parse(r#"{"a":[1,"two",false,null,{"k":"v"}]}"#).unwrap();
        let arr = v.get_array("a").unwrap();
        assert_eq!(arr.len(), 5);
        assert_eq!(arr[0].as_u64(), Some(1));
        assert_eq!(arr[1].as_str(), Some("two"));
        assert_eq!(arr[2].as_bool(), Some(false));
        assert_eq!(arr[3], JsonValue::Null);
        assert_eq!(arr[4].get_str("k"), Some("v"));
    }

    #[test]
    fn toml_manifest_parses() {
        let dir = temp_dir("manifest");
        let path = dir.join("plugin.toml");
        fs::write(&path, r#"
id = "comments"
name = "Comments"
version = "0.1.0"
description = "Adds comments"
command = "python3"
args = ["{plugin_dir}/plugin.py"]

[capabilities]
inspect = true
commands = true
annotations = true
analyze = false
"#).unwrap();
        let m = parse_plugin_manifest(&path).unwrap();
        assert_eq!(m.id, "comments");
        assert_eq!(m.name, "Comments");
        assert_eq!(m.command, "python3");
        assert_eq!(m.args, vec!["{plugin_dir}/plugin.py"]);
        assert!(m.has_capability("inspect"));
        assert!(m.has_capability("commands"));
        assert!(m.has_capability("annotations"));
        assert!(!m.has_capability("analyze"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn manifest_rejects_bad_id() {
        let dir = temp_dir("badid");
        let path = dir.join("plugin.toml");
        fs::write(&path, "id = \"Bad Id\"\ncommand = \"x\"\n").unwrap();
        let err = parse_plugin_manifest(&path).unwrap_err();
        assert!(err.contains("invalid plugin id"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn process_hello_and_inspect() {
        let dir = temp_dir("proc");
        let script = dir.join("p.py");
        fs::write(&script, r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    rid = req.get("id")
    if op == "hello":
        print(json.dumps({"id": rid, "ok": True, "name": "t", "version": "1", "capabilities": ["inspect"]}))
    elif op == "inspect":
        print(json.dumps({"id": rid, "ok": True, "fields": [{"label": "A", "value": str(req.get("offset"))}]}))
    elif op == "shutdown":
        print(json.dumps({"id": rid, "ok": True}))
        break
    else:
        print(json.dumps({"id": rid, "ok": False, "error": "no"}))
    sys.stdout.flush()
"#).unwrap();
        let manifest = PluginManifest {
            id: "t".into(), name: "t".into(), version: "1".into(), description: "".into(),
            command: "python3".into(), args: vec![script.to_string_lossy().to_string()],
            capabilities: vec!["inspect".into()], dir: dir.clone(), manifest_path: dir.join("plugin.toml"),
        };
        let handle = PluginHandle::new(manifest, true);
        let fields = handle.inspect(None, 42, 100, None).unwrap();
        assert_eq!(fields, vec![InspectorField { label: "A".into(), value: "42".into() }]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn process_annotations_round_trip() {
        let dir = temp_dir("ann");
        let script = dir.join("p.py");
        fs::write(&script, r#"
import json, sys
comments = {}
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op"); rid = req.get("id")
    if op == "set_annotation":
        off = str(req.get("offset"))
        c = req.get("comment", "")
        if c == "": comments.pop(off, None)
        else: comments[off] = c
        print(json.dumps({"id": rid, "ok": True, "message": "ok"}))
    elif op == "get_annotations":
        start=req.get("start",0); end=req.get("end",0)
        anns=[{"offset":int(k),"length":1,"comment":v} for k,v in comments.items() if start <= int(k) <= end]
        print(json.dumps({"id": rid, "ok": True, "annotations": anns}))
    elif op == "shutdown":
        print(json.dumps({"id": rid, "ok": True}))
        break
    else:
        print(json.dumps({"id": rid, "ok": False, "error": "no"}))
    sys.stdout.flush()
"#).unwrap();
        let manifest = PluginManifest {
            id: "t".into(), name: "t".into(), version: "1".into(), description: "".into(),
            command: "python3".into(), args: vec![script.to_string_lossy().to_string()],
            capabilities: vec!["annotations".into()], dir: dir.clone(), manifest_path: dir.join("plugin.toml"),
        };
        let handle = PluginHandle::new(manifest, true);
        handle.set_annotation(None, 7, "hello").unwrap();
        let anns = handle.get_annotations(None, 0, 16).unwrap();
        assert!(anns.iter().any(|a| a.offset == 7 && a.comment == "hello"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn process_invoke_command_sends_selection_hex() {
        let dir = temp_dir("invoke");
        let script = dir.join("p.py");
        fs::write(&script, r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op"); rid = req.get("id")
    if op == "invoke_command":
        print(json.dumps({"id": rid, "ok": True, "message": req.get("selection_hex") or "missing"}))
    elif op == "shutdown":
        print(json.dumps({"id": rid, "ok": True})); break
    else:
        print(json.dumps({"id": rid, "ok": False, "error": "no"}))
    sys.stdout.flush()
"#).unwrap();
        let manifest = PluginManifest {
            id: "t".into(), name: "t".into(), version: "1".into(), description: "".into(),
            command: "python3".into(), args: vec![script.to_string_lossy().to_string()],
            capabilities: vec!["commands".into()], dir: dir.clone(), manifest_path: dir.join("plugin.toml"),
        };
        let handle = PluginHandle::new(manifest, true);
        let bytes = [0xDEu8, 0xAD, 0xBE, 0xEF];
        let result = handle.invoke_command(PluginCommandContext {
            command: "xor_ff",
            file: None,
            offset: 0,
            file_len: 4,
            selection: Some((0, 3)),
            selection_bytes: Some(&bytes),
            arg: None,
        }).unwrap();
        assert_eq!(result.message, "DEADBEEF");
        let result = handle.invoke_command(PluginCommandContext {
            command: "xor_ff",
            file: None,
            offset: 0,
            file_len: 4,
            selection: None,
            selection_bytes: None,
            arg: None,
        }).unwrap();
        assert_eq!(result.message, "missing");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn discover_finds_plugins_in_dir() {
        let dir = temp_dir("discover");
        let pdir = dir.join("myplug");
        fs::create_dir_all(&pdir).unwrap();
        fs::write(pdir.join("plugin.toml"), "id = \"myplug\"\nname=\"Mine\"\ncommand=\"echo\"\n").unwrap();
        // Point HEXFORGE_PLUGIN_PATH at our dir.
        std::env::set_var("HEXFORGE_PLUGIN_PATH", &dir);
        let settings = PluginSettings { disabled: vec![] };
        let mgr = PluginManager::discover(&settings);
        std::env::remove_var("HEXFORGE_PLUGIN_PATH");
        assert!(mgr.plugins.iter().any(|p| p.manifest.id == "myplug"));
        let _ = fs::remove_dir_all(dir);
    }
}
