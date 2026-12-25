use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use gdk::Key;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{
    Align, ApplicationWindow, Box as GtkBox, Button, Entry, FileChooserAction, FileChooserNative,
    Label, Orientation, PolicyType, ResponseType, ScrolledWindow, Separator, Widget,
};
use hexcore::{classify, ByteSource, EditableDocument, SearchEngine};
use hexdisasm::{Bitness, DecodedInstruction, FlowControl, Format, Syntax};

 use crate::plugin;
use crate::plugin::{PluginAnnotation, PluginCommandContext, PluginHandle, PluginInvocationResult, PluginManager, PluginSettings};

const BYTES_PER_ROW: usize = 16;
const SIDEBAR_DEFAULT_WIDTH: i32 = 300;
const SIDEBAR_MIN_WIDTH: i32 = 140;
/// Hex-pane width that keeps a full 16-byte row (hex + ASCII) visible
/// beside its scrollbar. Below this the sidebar gives up width first.
/// (The header row keeps the window itself above ~920px wide, so this
/// floor must stay well under that minus the sidebar minimum.)
const GRID_PREFERRED_MIN_WIDTH: i32 = 680;
const SIDEBAR_HANDLE_WIDTH: i32 = 5;
const ROW_HEIGHT: f32 = 20.0;
const GUTTER_WIDTH: f32 = 92.0;
const ASCII_GAP: f32 = 18.0;
const LEFT_PAD: f32 = 12.0;
const TOP_PAD: f32 = 8.0;
const MONO_FONT: &str = "Monospace 10";
const SEARCH_RESULT_CAP: usize = 4096;
const MAX_RECENT_FILES: usize = 10;
/// Bytes decoded ahead from the first visible hex row. The disassembly pane
/// only ever requests this visible-region window, never the whole file.
const DISASM_WINDOW_BYTES: u64 = 4096;
/// Vertical spacing of one disassembly line in the pane.
const DISASM_LINE_HEIGHT: f32 = 20.0;
/// Width of the bytes column in a disassembly line (fits an 8-byte instruction).
const DISASM_BYTES_COL_WIDTH: usize = 23;

#[derive(Clone, Debug, Eq, PartialEq)]
struct AppSettings {
    backup_on_save: bool,
    edit_mode_by_default: bool,
    paste_overflow_warning: bool,
    paste_overflow_insert_after: bool,
    disabled_plugins: Vec<String>,
    window_width: i32,
    window_height: i32,
    theme: String,
    /// Recently opened files, most recent first, deduplicated.
    recent_files: Vec<PathBuf>,
    /// Shortcut overrides keyed by `ShortcutAction::id()`; absent means the
    /// built-in default (`"None"` explicitly disables a binding).
    keybindings: std::collections::BTreeMap<String, String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            backup_on_save: false,
            edit_mode_by_default: false,
            paste_overflow_warning: true,
            paste_overflow_insert_after: true,
            disabled_plugins: Vec::new(),
            window_width: 1180,
            window_height: 760,
            theme: "light".to_string(),
            recent_files: Vec::new(),
            keybindings: std::collections::BTreeMap::new(),
        }
    }
}

impl AppSettings {
    fn config_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
        base.map(|b| b.join("hexforge").join("settings.conf"))
    }

    fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        Self::from_text(&text)
    }

    fn from_text(text: &str) -> Self {
        let mut settings = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let raw = value.trim();
            match key {
                "backup_on_save" => settings.backup_on_save = matches!(raw, "1" | "true" | "yes" | "on"),
                "edit_mode_by_default" => settings.edit_mode_by_default = matches!(raw, "1" | "true" | "yes" | "on"),
                "paste_overflow_warning" => settings.paste_overflow_warning = matches!(raw, "1" | "true" | "yes" | "on"),
                "paste_overflow_insert_after" => settings.paste_overflow_insert_after = matches!(raw, "1" | "true" | "yes" | "on"),
                "disabled_plugins" => {
                    settings.disabled_plugins = raw
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    settings.disabled_plugins.sort();
                    settings.disabled_plugins.dedup();
                }
                "window_width" => {
                    if let Ok(v) = raw.parse::<i32>() { settings.window_width = v; }
                }
                "window_height" => {
                    if let Ok(v) = raw.parse::<i32>() { settings.window_height = v; }
                }
                "theme" if !raw.is_empty() => {
                    settings.theme = raw.to_string();
                }
                key if key.starts_with("keybinding.") => {
                    let id = &key["keybinding.".len()..];
                    if let Some(action) = shortcut_action_by_id(id) {
                        if raw.eq_ignore_ascii_case("none") {
                            settings.set_shortcut(action, None);
                        } else if let Some(shortcut) = Shortcut::parse(raw) {
                            settings.set_shortcut(action, Some(shortcut));
                        }
                    }
                }
                // One line per entry, most recent first; a repeated key
                // (rather than a comma list) so paths containing ',' or
                // '=' survive the round trip.
                "recent_file" if !raw.is_empty() => {
                    settings.recent_files.push(PathBuf::from(raw));
                }
                _ => {}
            }
        }
        // Keep the first (most recent) occurrence of each path.
        let mut seen = std::collections::HashSet::new();
        settings.recent_files.retain(|p| seen.insert(p.clone()));
        settings.recent_files.truncate(MAX_RECENT_FILES);
        settings
    }

    fn to_text(&self) -> String {
        let mut text = format!(
            "backup_on_save={}\nedit_mode_by_default={}\npaste_overflow_warning={}\npaste_overflow_insert_after={}\ndisabled_plugins={}\nwindow_width={}\nwindow_height={}\ntheme={}\n",
            self.backup_on_save,
            self.edit_mode_by_default,
            self.paste_overflow_warning,
            self.paste_overflow_insert_after,
            self.disabled_plugins.join(","),
            self.window_width,
            self.window_height,
            self.theme,
        );
        for path in &self.recent_files {
            text.push_str(&format!("recent_file={}\n", path.display()));
        }
        for (action_id, shortcut) in &self.keybindings {
            text.push_str(&format!("keybinding.{action_id}={shortcut}\n"));
        }
        text
    }

    fn save(&self) -> Result<(), String> {
        let Some(path) = Self::config_path() else {
            return Err("Cannot determine config directory".into());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, self.to_text()).map_err(|e| e.to_string())
    }

    /// Move `path` to the front of the recents list, dropping any older
    /// duplicate and anything past the cap.
    fn remember_recent(&mut self, path: PathBuf) {
        self.recent_files.retain(|p| p != &path);
        self.recent_files.insert(0, path);
        self.recent_files.truncate(MAX_RECENT_FILES);
    }

    fn forget_recent(&mut self, path: &std::path::Path) {
        self.recent_files.retain(|p| p.as_path() != path);
    }

    /// Recorded paths that still exist as regular files, in menu order.
    fn existing_recent_files(&self) -> Vec<PathBuf> {
        self.recent_files
            .iter()
            .filter(|p| p.is_file())
            .cloned()
            .collect()
    }

    fn shortcut(&self, action: ShortcutAction) -> Option<Shortcut> {
        match self.keybindings.get(action.id()) {
            Some(raw) if raw.eq_ignore_ascii_case("none") => None,
            Some(raw) => Shortcut::parse(raw).or_else(|| action.default_shortcut()),
            None => action.default_shortcut(),
        }
    }

    fn shortcut_label(&self, action: ShortcutAction) -> String {
        self.shortcut(action)
            .map(|shortcut| shortcut.format())
            .unwrap_or_else(|| "Unassigned".to_string())
    }

    fn set_shortcut(&mut self, action: ShortcutAction, shortcut: Option<Shortcut>) {
        if shortcut == action.default_shortcut() {
            self.keybindings.remove(action.id());
        } else {
            let value = shortcut
                .map(|shortcut| shortcut.format())
                .unwrap_or_else(|| "None".to_string());
            self.keybindings.insert(action.id().to_string(), value);
        }
    }

    fn reset_shortcut(&mut self, action: ShortcutAction) {
        self.keybindings.remove(action.id());
    }

    fn shortcut_conflict(
        &self,
        action: ShortcutAction,
        shortcut: Shortcut,
    ) -> Option<ShortcutAction> {
        SHORTCUT_DEFS
            .iter()
            .map(|def| def.action)
            .find(|&other| other != action && self.shortcut(other) == Some(shortcut))
    }

    fn shortcut_action_for(&self, pressed: Shortcut) -> Option<ShortcutAction> {
        SHORTCUT_DEFS
            .iter()
            .map(|def| def.action)
            .find(|&action| self.shortcut(action) == Some(pressed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Shortcut {
    key: Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
    super_key: bool,
}

impl Shortcut {
    fn from_event(key: Key, mods: gtk::gdk::ModifierType) -> Self {
        Self {
            key: normalize_shortcut_key(key),
            ctrl: mods.contains(gtk::gdk::ModifierType::CONTROL_MASK),
            shift: mods.contains(gtk::gdk::ModifierType::SHIFT_MASK),
            alt: mods.contains(gtk::gdk::ModifierType::ALT_MASK),
            super_key: mods.contains(gtk::gdk::ModifierType::SUPER_MASK)
                || mods.contains(gtk::gdk::ModifierType::META_MASK),
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let mut tokens: Vec<&str> = text.split('+').map(str::trim).collect();
        let key_token = tokens.pop()?;
        if key_token.is_empty() {
            return None;
        }
        let mut ctrl = false;
        let mut shift = false;
        let mut alt = false;
        let mut super_key = false;
        for token in tokens {
            if token.is_empty() {
                return None;
            }
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "primary" => ctrl = true,
                "shift" => shift = true,
                "alt" => alt = true,
                "super" | "meta" | "win" | "windows" => super_key = true,
                _ => return None,
            }
        }
        let key = parse_shortcut_key(key_token)?;
        if is_modifier_key(key) || key == Key::VoidSymbol {
            return None;
        }
        Some(Self {
            key: normalize_shortcut_key(key),
            ctrl,
            shift,
            alt,
            super_key,
        })
    }

    fn format(&self) -> String {
        let mut out = String::new();
        if self.ctrl {
            out.push_str("Ctrl+");
        }
        if self.shift {
            out.push_str("Shift+");
        }
        if self.alt {
            out.push_str("Alt+");
        }
        if self.super_key {
            out.push_str("Super+");
        }
        out.push_str(&shortcut_key_label(self.key));
        out
    }

    fn to_gtk_accel(self) -> String {
        let mut out = String::new();
        if self.ctrl {
            out.push_str("<Primary>");
        }
        if self.shift {
            out.push_str("<Shift>");
        }
        if self.alt {
            out.push_str("<Alt>");
        }
        if self.super_key {
            out.push_str("<Super>");
        }
        let name = self
            .key
            .name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| "x".to_string());
        out.push_str(&name);
        out
    }
}

fn normalize_shortcut_key(key: Key) -> Key {
    if key
        .to_unicode()
        .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        key.to_lower()
    } else {
        key
    }
}

fn is_modifier_key(key: Key) -> bool {
    matches!(
        key,
        Key::Shift_L
            | Key::Shift_R
            | Key::Control_L
            | Key::Control_R
            | Key::Alt_L
            | Key::Alt_R
            | Key::Super_L
            | Key::Super_R
            | Key::Meta_L
            | Key::Meta_R
            | Key::Hyper_L
            | Key::Hyper_R
            | Key::Caps_Lock
            | Key::Shift_Lock
            | Key::Num_Lock
            | Key::ISO_Level3_Shift
            | Key::ISO_Level5_Shift
    )
}

fn parse_shortcut_key(token: &str) -> Option<Key> {
    let lower = token.to_ascii_lowercase();
    let key = match lower.as_str() {
        "delete" | "del" => Key::Delete,
        "backspace" | "back_space" | "bksp" => Key::BackSpace,
        "escape" | "esc" => Key::Escape,
        "enter" | "return" => Key::Return,
        "space" | "spacebar" => Key::space,
        "tab" => Key::Tab,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "pageup" | "page_up" | "pgup" => Key::Page_Up,
        "pagedown" | "page_down" | "pgdn" => Key::Page_Down,
        "home" => Key::Home,
        "end" => Key::End,
        "insert" | "ins" => Key::Insert,
        ";" | "semicolon" => Key::semicolon,
        "," | "comma" => Key::comma,
        "." | "period" | "dot" => Key::period,
        "/" | "slash" => Key::slash,
        "\\" | "backslash" => Key::backslash,
        "'" | "apostrophe" => Key::apostrophe,
        "[" | "bracketleft" => Key::bracketleft,
        "]" | "bracketright" => Key::bracketright,
        "-" | "minus" => Key::minus,
        "=" | "equal" => Key::equal,
        "+" | "plus" => Key::plus,
        "`" | "grave" => Key::grave,
        _ => {
            let chars: Vec<char> = token.chars().collect();
            if chars.len() == 1 && chars[0].is_ascii_alphanumeric() {
                let name = chars[0].to_ascii_lowercase().to_string();
                return Key::from_name(name.as_str());
            }
            if let Some(number) = lower
                .strip_prefix('f')
                .and_then(|digits| digits.parse::<u8>().ok())
            {
                if (1..=24).contains(&number) {
                    return Key::from_name(format!("F{number}").as_str());
                }
            }
            return Key::from_name(token);
        }
    };
    Some(key)
}

fn shortcut_key_label(key: Key) -> String {
    match key {
        Key::Delete => return "Delete".to_string(),
        Key::BackSpace => return "Backspace".to_string(),
        Key::Escape => return "Escape".to_string(),
        Key::Return => return "Enter".to_string(),
        Key::space => return "Space".to_string(),
        Key::Tab => return "Tab".to_string(),
        Key::Up => return "Up".to_string(),
        Key::Down => return "Down".to_string(),
        Key::Left => return "Left".to_string(),
        Key::Right => return "Right".to_string(),
        Key::Page_Up => return "PageUp".to_string(),
        Key::Page_Down => return "PageDown".to_string(),
        Key::Home => return "Home".to_string(),
        Key::End => return "End".to_string(),
        Key::Insert => return "Insert".to_string(),
        Key::plus => return "Plus".to_string(),
        Key::semicolon => return ";".to_string(),
        Key::comma => return ",".to_string(),
        Key::period => return ".".to_string(),
        Key::slash => return "/".to_string(),
        Key::backslash => return "\\".to_string(),
        Key::apostrophe => return "'".to_string(),
        Key::bracketleft => return "[".to_string(),
        Key::bracketright => return "]".to_string(),
        Key::minus => return "-".to_string(),
        Key::equal => return "=".to_string(),
        Key::grave => return "`".to_string(),
        _ => {}
    }
    if let Some(ch) = key.to_unicode() {
        if ch.is_ascii_alphabetic() {
            return ch.to_ascii_uppercase().to_string();
        }
        if ch.is_ascii_digit() {
            return ch.to_string();
        }
    }
    key.name()
        .map(|name| name.to_string())
        .unwrap_or_else(|| "Unknown".to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ShortcutAction {
    Open,
    Save,
    SaveAs,
    Quit,
    Undo,
    Redo,
    RedoAlt,
    Find,
    FindNext,
    FindPrev,
    Goto,
    Copy,
    Paste,
    SelectAll,
    BookmarkToggle,
    BookmarkNext,
    BookmarkPrev,
    Delete,
    Backspace,
    ClearSelection,
    EditInstruction,
    ToggleDisasm,
    Settings,
    Comment,
}

struct ShortcutActionDef {
    action: ShortcutAction,
    id: &'static str,
    label: &'static str,
    default: &'static str,
    window_action: Option<&'static str>,
}

const SHORTCUT_DEFS: &[ShortcutActionDef] = &[
    ShortcutActionDef {
        action: ShortcutAction::Open,
        id: "open",
        label: "Open file",
        default: "Ctrl+O",
        window_action: Some("win.open"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Save,
        id: "save",
        label: "Save",
        default: "Ctrl+S",
        window_action: Some("win.save"),
    },
    ShortcutActionDef {
        action: ShortcutAction::SaveAs,
        id: "save-as",
        label: "Save As…",
        default: "Ctrl+Shift+S",
        window_action: Some("win.save-as"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Quit,
        id: "quit",
        label: "Quit",
        default: "Ctrl+Q",
        window_action: Some("win.quit"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Undo,
        id: "undo",
        label: "Undo",
        default: "Ctrl+Z",
        window_action: Some("win.undo"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Redo,
        id: "redo",
        label: "Redo",
        default: "Ctrl+Y",
        window_action: Some("win.redo"),
    },
    ShortcutActionDef {
        action: ShortcutAction::RedoAlt,
        id: "redo-alt",
        label: "Redo (alternate)",
        default: "Ctrl+Shift+Z",
        window_action: Some("win.redo"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Find,
        id: "find",
        label: "Find",
        default: "Ctrl+F",
        window_action: Some("win.find"),
    },
    ShortcutActionDef {
        action: ShortcutAction::FindNext,
        id: "find-next",
        label: "Find next / next search result",
        default: "F3",
        window_action: Some("win.find-next"),
    },
    ShortcutActionDef {
        action: ShortcutAction::FindPrev,
        id: "find-prev",
        label: "Find previous / previous search result",
        default: "Shift+F3",
        window_action: Some("win.find-prev"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Goto,
        id: "goto",
        label: "Go to offset",
        default: "Ctrl+G",
        window_action: Some("win.goto"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Copy,
        id: "copy",
        label: "Copy selection as hex",
        default: "Ctrl+C",
        window_action: None,
    },
    ShortcutActionDef {
        action: ShortcutAction::Paste,
        id: "paste",
        label: "Paste hex bytes (insert at caret / over selection)",
        default: "Ctrl+V",
        window_action: None,
    },
    ShortcutActionDef {
        action: ShortcutAction::SelectAll,
        id: "select-all",
        label: "Select all",
        default: "Ctrl+A",
        window_action: None,
    },
    ShortcutActionDef {
        action: ShortcutAction::BookmarkToggle,
        id: "bookmark-toggle",
        label: "Toggle bookmark at caret",
        default: "Ctrl+B",
        window_action: Some("win.bookmark-toggle"),
    },
    ShortcutActionDef {
        action: ShortcutAction::BookmarkNext,
        id: "bookmark-next",
        label: "Next bookmark",
        default: "F2",
        window_action: Some("win.bookmark-next"),
    },
    ShortcutActionDef {
        action: ShortcutAction::BookmarkPrev,
        id: "bookmark-prev",
        label: "Previous bookmark",
        default: "Shift+F2",
        window_action: Some("win.bookmark-prev"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Delete,
        id: "delete",
        label: "Delete selection/byte at caret (shrinks file)",
        default: "Delete",
        window_action: None,
    },
    ShortcutActionDef {
        action: ShortcutAction::Backspace,
        id: "backspace",
        label: "Zero selection/byte at caret (0x00, no resize)",
        default: "Backspace",
        window_action: None,
    },
    ShortcutActionDef {
        action: ShortcutAction::ClearSelection,
        id: "clear-selection",
        label: "Clear selection/highlight",
        default: "Escape",
        window_action: None,
    },
    ShortcutActionDef {
        action: ShortcutAction::EditInstruction,
        id: "edit-instruction",
        label: "Edit instruction…",
        default: "Ctrl+Shift+E",
        window_action: Some("win.edit-instruction"),
    },
    ShortcutActionDef {
        action: ShortcutAction::ToggleDisasm,
        id: "toggle-disasm",
        label: "Toggle disassembly pane",
        default: "",
        window_action: Some("win.toggle-disasm"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Settings,
        id: "settings",
        label: "Open Settings",
        default: "Ctrl+,",
        window_action: Some("win.settings"),
    },
    ShortcutActionDef {
        action: ShortcutAction::Comment,
        id: "comment",
        label: "Add/edit comment at caret (Comments plugin)",
        default: ";",
        window_action: None,
    },
];

impl ShortcutAction {
    fn def(self) -> &'static ShortcutActionDef {
        SHORTCUT_DEFS
            .iter()
            .find(|def| def.action == self)
            .expect("every ShortcutAction has a definition")
    }

    fn id(self) -> &'static str {
        self.def().id
    }

    fn label(self) -> &'static str {
        self.def().label
    }

    fn default_shortcut(self) -> Option<Shortcut> {
        let default = self.def().default;
        if default.is_empty() {
            None
        } else {
            Shortcut::parse(default)
        }
    }
}

fn shortcut_action_by_id(id: &str) -> Option<ShortcutAction> {
    SHORTCUT_DEFS
        .iter()
        .find(|def| def.id == id)
        .map(|def| def.action)
}

fn all_window_actions() -> Vec<&'static str> {
    let mut actions = Vec::new();
    for def in SHORTCUT_DEFS {
        if let Some(action) = def.window_action {
            if !actions.contains(&action) {
                actions.push(action);
            }
        }
    }
    actions
}

fn window_accels_for_action(settings: &AppSettings, action: &str) -> Vec<String> {
    let mut accels = Vec::new();
    for def in SHORTCUT_DEFS {
        if def.window_action == Some(action) {
            if let Some(shortcut) = settings.shortcut(def.action) {
                let accel = shortcut.to_gtk_accel();
                if !accels.contains(&accel) {
                    accels.push(accel);
                }
            }
        }
    }
    accels
}

fn apply_shortcut_accels_for_app(app: &gtk::Application, settings: &AppSettings) {
    for action in all_window_actions() {
        let accels = window_accels_for_action(settings, action);
        let refs: Vec<&str> = accels.iter().map(String::as_str).collect();
        app.set_accels_for_action(action, &refs);
    }
}

fn clear_shortcut_accels_for_app(app: &gtk::Application) {
    for action in all_window_actions() {
        app.set_accels_for_action(action, &[]);
    }
}

fn restore_shortcut_accels(window: &ApplicationWindow, app_state: &AppState) {
    let settings = app_state.inner.borrow().settings.clone();
    if let Some(app) = window.application() {
        apply_shortcut_accels_for_app(&app, &settings);
    }
}

fn apply_shortcut_accels(window: &ApplicationWindow, app_state: &AppState) {
    restore_shortcut_accels(window, app_state);
    let (settings, save_as_button, edit_button) = {
        let state = app_state.inner.borrow();
        (
            state.settings.clone(),
            state.save_as_button.clone(),
            state.disasm_edit_button.clone(),
        )
    };
    if let Some(button) = save_as_button {
        button.set_tooltip_text(Some(&format!(
            "Save a copy to another file ({})",
            settings.shortcut_label(ShortcutAction::SaveAs)
        )));
    }
    if let Some(button) = edit_button {
        button.set_tooltip_text(Some(&format!(
            "Edit instruction at caret ({})",
            settings.shortcut_label(ShortcutAction::EditInstruction)
        )));
    }
}

fn bookmark_shortcut_hint(settings: &AppSettings) -> String {
    format!(
        "{} toggle, {}/{} next/prev.",
        settings.shortcut_label(ShortcutAction::BookmarkToggle),
        settings.shortcut_label(ShortcutAction::BookmarkNext),
        settings.shortcut_label(ShortcutAction::BookmarkPrev),
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SearchPattern {
    Bytes(Vec<Option<u8>>),
    Ascii(Vec<u8>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchMode {
    Hex,
    Text,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaretPane {
    Hex,
    Ascii,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchDirection {
    Forward,
    Backward,
}

enum SearchCompletion {
    Found { offset: u64, wrapped: bool },
    NotFound,
    Count(hexcore::FindAll),
}

#[derive(Clone)]
pub struct AppState {
    inner: Rc<RefCell<DocumentState>>,
}

struct DocumentState {
    document: Option<Arc<std::sync::Mutex<EditableDocument>>>,
    document_epoch: u64,
    path: Option<PathBuf>,
    file_len: u64,
    top_row: u64,
    visible_rows: u64,
    caret: u64,
    nibble_high: bool,
    caret_pane: CaretPane,
    selection_anchor: Option<u64>,
    highlighter: Option<u64>,
    adjustment: Option<gtk::Adjustment>,
    status: Option<Label>,
    title_label: Option<Label>,
    save_button: Option<Button>,
    save_as_button: Option<Button>,
    undo_button: Option<Button>,
    redo_button: Option<Button>,
    cancel_button: Option<Button>,
    wrap_check: Option<gtk::CheckButton>,
    search_entry: Option<Entry>,
    search_mode_combo: Option<gtk::ComboBoxText>,
    history_combo: Option<gtk::ComboBoxText>,
    edit_mode_check: Option<gtk::CheckButton>,
    edit_mode: bool,
    settings: AppSettings,
    theme: crate::theme::Theme,
    theme_provider: Option<gtk::CssProvider>,
    grid_widget: Option<HexGridWidget>,
    search_history: Vec<String>,
    search_results: Vec<u64>,
    search_result_index: usize,
    search_results_query: Option<String>,
    search_result_label: Option<Label>,
    bookmarks: Vec<u64>,
    inspector_label: Option<Label>,
    bookmarks_label: Option<Label>,
    plugin_manager: PluginManager,
    plugin_annotations: std::collections::BTreeMap<u64, String>,
    plugin_inspector_fields: Vec<plugin::InspectorField>,
    plugin_annotation_generation: u64,
    plugin_inspector_generation: u64,
    worker_generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    recents_menu: Option<gio::Menu>,
    disasm_enabled: bool,
    disasm_syntax: Syntax,
    disasm_bitness_override: Option<Bitness>,
    disasm_effective_bitness: Bitness,
    disasm_lines: Vec<DisasmLine>,
    disasm_top_line: u64,
    disasm_generation: u64,
    disasm_cache: Option<(u64, u64, u64, u8, u8)>,
    disasm_label: Option<Label>,
    disasm_widget: Option<DisasmWidget>,
    disasm_adjustment: Option<gtk::Adjustment>,
    disasm_edit_button: Option<Button>,
}

impl AppState {
    pub fn new() -> Self {
        let settings = AppSettings::load();
        let edit_mode = settings.edit_mode_by_default;
        let plugin_settings = PluginSettings {
            disabled: settings.disabled_plugins.clone(),
        };
        let plugin_manager = PluginManager::discover(&plugin_settings);
        let theme = crate::theme::discover_themes().resolve(&settings.theme);
        Self {
            inner: Rc::new(RefCell::new(DocumentState {
                document: None,
                document_epoch: 0,
                path: None,
                file_len: 0,
                top_row: 0,
                visible_rows: 16,
                caret: 0,
                nibble_high: true,
                caret_pane: CaretPane::Hex,
                selection_anchor: None,
                highlighter: None,
                adjustment: None,
                status: None,
                title_label: None,
                save_button: None,
                save_as_button: None,
                undo_button: None,
                redo_button: None,
                cancel_button: None,
                wrap_check: None,
                search_entry: None,
                search_mode_combo: None,
                history_combo: None,
                edit_mode_check: None,
                edit_mode,
                settings,
                theme,
                theme_provider: None,
                grid_widget: None,
                search_history: Vec::new(),
                search_results: Vec::new(),
                search_result_index: 0,
                search_results_query: None,
                search_result_label: None,
                bookmarks: Vec::new(),
                inspector_label: None,
                bookmarks_label: None,
                plugin_manager,
                plugin_annotations: std::collections::BTreeMap::new(),
                plugin_inspector_fields: Vec::new(),
                plugin_annotation_generation: 0,
                plugin_inspector_generation: 0,
                worker_generation: 0,
                cancel: None,
                recents_menu: None,
                disasm_enabled: false,
                disasm_syntax: Syntax::Nasm,
                disasm_bitness_override: None,
                disasm_effective_bitness: Bitness::Bits64,
                disasm_lines: Vec::new(),
                disasm_top_line: 0,
                disasm_generation: 0,
                disasm_cache: None,
                disasm_label: None,
                disasm_widget: None,
                disasm_adjustment: None,
                disasm_edit_button: None,
            })),
        }
    }

    pub fn window_size(&self) -> (i32, i32) {
        let s = self.inner.borrow();
        (s.settings.window_width.clamp(600, 8000), s.settings.window_height.clamp(400, 8000))
    }

    pub fn save_window_size(&self, width: i32, height: i32) {
        if width < 200 || height < 200 {
            return;
        }
        let mut s = self.inner.borrow_mut();
        if s.settings.window_width == width && s.settings.window_height == height {
            return;
        }
        s.settings.window_width = width;
        s.settings.window_height = height;
        let _ = s.settings.save();
    }

    /// Install the currently resolved theme on the display (dark-chrome
    /// preference + CSS provider). Safe to call before GTK is initialized:
    /// it then only leaves the provider unset for a later call.
    fn apply_current_theme(&self) {
        let (theme, old_provider) = {
            let mut state = self.inner.borrow_mut();
            (state.theme.clone(), state.theme_provider.take())
        };
        let provider = crate::theme::apply_to_display(&theme, old_provider.as_ref());
        self.inner.borrow_mut().theme_provider = provider;
    }

    /// Persist `theme` as the active theme, install it, and redraw the grid.
    fn set_theme(&self, theme: crate::theme::Theme) {
        {
            let mut state = self.inner.borrow_mut();
            state.settings.theme = theme.id.clone();
            let _ = state.settings.save();
            state.theme = theme;
        }
        self.apply_current_theme();
        if let Some(widget) = self.inner.borrow().grid_widget.clone() {
            widget.queue_draw();
        }
        if let Some(widget) = self.inner.borrow().disasm_widget.clone() {
            widget.queue_draw();
        }
    }

    /// Apply a shortcut override, rejecting conflicts with another action.
    /// Callers re-apply window accelerators via `apply_shortcut_accels`.
    fn set_shortcut_binding(
        &self,
        action: ShortcutAction,
        shortcut: Option<Shortcut>,
    ) -> Result<(), String> {
        {
            let mut state = self.inner.borrow_mut();
            if let Some(shortcut) = shortcut {
                if let Some(other) = state.settings.shortcut_conflict(action, shortcut) {
                    return Err(format!(
                        "{} is already assigned to {}",
                        shortcut.format(),
                        other.label()
                    ));
                }
            }
            state.settings.set_shortcut(action, shortcut);
            let _ = state.settings.save();
        }
        self.refresh_inspector();
        Ok(())
    }

    fn reset_shortcut_binding(&self, action: ShortcutAction) {
        {
            let mut state = self.inner.borrow_mut();
            state.settings.reset_shortcut(action);
            let _ = state.settings.save();
        }
        self.refresh_inspector();
    }

    fn reset_all_shortcut_bindings(&self) {
        {
            let mut state = self.inner.borrow_mut();
            state.settings.keybindings.clear();
            let _ = state.settings.save();
        }
        self.refresh_inspector();
    }

    fn len(&self) -> u64 {
        self.inner.borrow().file_len
    }

    fn update_edit_actions(state: &DocumentState) {
        let dirty = state
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        let can_undo = state.edit_mode
            && state
                .document
                .as_ref()
                .is_some_and(|doc| doc.lock().map(|d| d.undo_depth() > 0).unwrap_or(false));
        let can_redo = state.edit_mode
            && state
                .document
                .as_ref()
                .is_some_and(|doc| doc.lock().map(|d| d.redo_depth() > 0).unwrap_or(false));
        if let Some(button) = &state.save_button {
            button.set_sensitive(dirty);
        }
        if let Some(button) = &state.save_as_button {
            // Save As also works on a clean document (makes a copy).
            button.set_sensitive(state.document.is_some());
        }
        if let Some(button) = &state.undo_button {
            button.set_sensitive(can_undo);
        }
        if let Some(button) = &state.redo_button {
            button.set_sensitive(can_redo);
        }
        if let Some(label) = &state.title_label {
            let name = state
                .path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "No file open".into());
            let mode = if state.edit_mode { "Edit" } else { "View" };
            let title = if dirty {
                format!("● [{mode}] {name}")
            } else {
                format!("[{mode}] {name}")
            };
            label.set_text(&title);
        }
    }

    fn cancel_active_search(state: &mut DocumentState) {
        if let Some(cancel) = state.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
            state.worker_generation = state.worker_generation.wrapping_add(1);
            if let Some(button) = &state.cancel_button {
                button.set_sensitive(false);
            }
        }
    }

    /// Shared post-mutation bookkeeping: refresh the cached length, clamp
    /// caret/selection/scroll for the new size, invalidate depends-on-offset
    /// caches on structural edits, and update action sensitivities.
    ///
    /// `shift` is `Some((offset, removed, inserted))` when the caller knows
    /// the exact splice so bookmarks can follow shifted bytes. `None` is used
    /// for undo/redo, where a length change clears bookmarks conservatively.
    /// Callers must have dropped any document mutex guard before calling.
    fn after_document_change(
        state: &mut DocumentState,
        old_len: u64,
        new_len: u64,
        shift: Option<(u64, u64, u64)>,
    ) {
        state.file_len = new_len;
        // Any document mutation invalidates deferred paste dialogs, even a
        // same-length edit inside the selection.
        state.document_epoch = state.document_epoch.wrapping_add(1);
        // Any byte change invalidates the decoded disassembly; discard stale
        // lines and in-flight decodes (their generation no longer matches).
        state.disasm_generation = state.disasm_generation.wrapping_add(1);
        state.disasm_lines.clear();
        state.disasm_cache = None;
        state.disasm_top_line = 0;
        if let Some(widget) = &state.disasm_widget {
            widget.queue_draw();
        }
        if old_len != new_len {
            state.search_results.clear();
            state.search_result_index = 0;
            state.search_results_query = None;
            state.highlighter = None;
            state.plugin_annotations.clear();
            state.plugin_inspector_fields.clear();
            state.plugin_annotation_generation =
                state.plugin_annotation_generation.wrapping_add(1);
            state.plugin_inspector_generation =
                state.plugin_inspector_generation.wrapping_add(1);
            match shift {
                Some((offset, removed, inserted)) => shift_bookmarks(
                    &mut state.bookmarks,
                    offset,
                    removed,
                    inserted,
                    new_len,
                ),
                None => state.bookmarks.clear(),
            }
        }
        if new_len == 0 {
            state.caret = 0;
            state.selection_anchor = None;
            state.highlighter = None;
            state.top_row = 0;
        } else {
            state.caret = state.caret.min(new_len - 1);
            if state
                .selection_anchor
                .is_some_and(|anchor| anchor >= new_len)
            {
                state.selection_anchor = None;
            }
            if state
                .highlighter
                .is_some_and(|offset| offset >= new_len)
            {
                state.highlighter = None;
            }
            let max_top = row_count(new_len).saturating_sub(page_rows(state));
            state.top_row = state.top_row.min(max_top);
        }
        configure_adjustment(state);
        Self::update_edit_actions(state);
    }

    pub fn self_test_m3(path: PathBuf) -> Result<(), String> {
        let mut document = EditableDocument::open(&path).map_err(|e| e.to_string())?;
        let original = document.read_byte(0).map_err(|e| e.to_string())?;
        let edited = (original & 0x0f) | (0x4 << 4);
        document
            .apply_edit(0, original, edited)
            .map_err(|e| e.to_string())?;
        if document.read_byte(0).map_err(|e| e.to_string())? != edited {
            return Err("overlay readback failed".into());
        }
        if !document.undo().map_err(|e| e.to_string())? {
            return Err("undo returned false".into());
        }
        if document.read_byte(0).map_err(|e| e.to_string())? != original {
            return Err("undo byte mismatch".into());
        }
        if !document.redo().map_err(|e| e.to_string())? {
            return Err("redo returned false".into());
        }
        document.save().map_err(|e| e.to_string())?;
        let saved = std::fs::read(&path).map_err(|e| e.to_string())?;
        if saved.first().copied() != Some(edited) {
            return Err("saved byte mismatch".into());
        }
        Ok(())
    }

    fn undo(&self, grid: &HexGrid) -> Result<(), String> {
        let mut state = self.inner.borrow_mut();
        if !state.edit_mode {
            set_status(&state, "View mode: enable Edit Mode to undo");
            return Ok(());
        }
        Self::cancel_active_search(&mut state);
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        let old_len = state.file_len;
        let (changed, new_len) = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            let changed = document.undo().map_err(|e| e.to_string())?;
            (changed, document.len())
        };
        if !changed {
            set_status(&state, "Nothing to undo");
            return Ok(());
        }
        Self::after_document_change(&mut state, old_len, new_len, None);
        set_status(&state, "Undo");
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
        self.refresh_result_label();
        self.refresh_plugin_annotations(grid);
        Ok(())
    }

    fn redo(&self, grid: &HexGrid) -> Result<(), String> {
        let mut state = self.inner.borrow_mut();
        if !state.edit_mode {
            set_status(&state, "View mode: enable Edit Mode to redo");
            return Ok(());
        }
        Self::cancel_active_search(&mut state);
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        let old_len = state.file_len;
        let (changed, new_len) = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            let changed = document.redo().map_err(|e| e.to_string())?;
            (changed, document.len())
        };
        if !changed {
            set_status(&state, "Nothing to redo");
            return Ok(());
        }
        Self::after_document_change(&mut state, old_len, new_len, None);
        set_status(&state, "Redo");
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
        self.refresh_result_label();
        self.refresh_plugin_annotations(grid);
        Ok(())
    }

    fn save(&self, grid: &HexGrid) -> Result<(), String> {
        let state = self.inner.borrow_mut();
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        let backup_on_save = state.settings.backup_on_save;
        let path = state.path.clone();
        if backup_on_save {
            let Some(path) = path.as_ref() else {
                return Err("No file path for backup".into());
            };
            let backup_path = PathBuf::from(format!("{}.bak", path.display()));
            std::fs::copy(path, &backup_path).map_err(|e| {
                format!("Backup to {} failed: {e}", backup_path.display())
            })?;
        }
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document.save().map_err(|e| e.to_string())?
        };
        Self::update_edit_actions(&state);
        let backup_note = if backup_on_save { " (backup .bak created)" } else { "" };
        let change_note = if outcome.old_len != outcome.new_len {
            format!(
                "length {} -> {} bytes",
                outcome.old_len, outcome.new_len
            )
        } else {
            format!("{} bytes changed", outcome.dirty_bytes)
        };
        set_status(
            &state,
            &format!(
                "Saved {} bytes ({}){}",
                outcome.bytes_written, change_note, backup_note
            ),
        );
        drop(state);
        grid.queue_draw();
        self.refresh_inspector();
        Ok(())
    }

    fn save_as(&self, dest: PathBuf, grid: &HexGrid) -> Result<(), String> {
        let mut state = self.inner.borrow_mut();
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        let backup_on_save = state.settings.backup_on_save;
        // Back up the file being replaced (the destination), not the source.
        let mut backup_note = "";
        if backup_on_save && dest.exists() {
            let backup_path = PathBuf::from(format!("{}.bak", dest.display()));
            std::fs::copy(&dest, &backup_path)
                .map_err(|e| format!("Backup to {} failed: {e}", backup_path.display()))?;
            backup_note = " (backup .bak created)";
        }
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document.save_as(&dest).map_err(|e| e.to_string())?
        };
        state.path = Some(dest.clone());
        // Plugin data is keyed by path; the new file has none of the old one's.
        state.plugin_annotations.clear();
        state.plugin_inspector_fields.clear();
        Self::update_edit_actions(&state);
        let change_note = if outcome.old_len != outcome.new_len {
            format!(
                "length {} -> {} bytes",
                outcome.old_len, outcome.new_len
            )
        } else {
            format!("{} bytes changed", outcome.dirty_bytes)
        };
        set_status(
            &state,
            &format!(
                "Saved as {} ({} bytes, {}){}",
                dest.display(),
                outcome.bytes_written,
                change_note,
                backup_note
            ),
        );
        drop(state);
        grid.queue_draw();
        self.refresh_inspector();
        self.refresh_plugin_annotations(grid);
        Ok(())
    }

    fn open_path(&self, path: PathBuf, grid: &HexGrid) -> Result<(), String> {
        let document = EditableDocument::open(&path).map_err(|e| e.to_string())?;
        let len = document.len();
        {
            let mut state = self.inner.borrow_mut();
            if let Some(cancel) = state.cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            state.document = Some(Arc::new(std::sync::Mutex::new(document)));
            state.document_epoch = state.document_epoch.wrapping_add(1);
            state.disasm_generation = state.disasm_generation.wrapping_add(1);
            state.disasm_lines.clear();
            state.disasm_cache = None;
            state.disasm_top_line = 0;
            state.path = Some(path.clone());
            // Record successful opens for File -> Recents. Canonicalize so
            // the same file opened via a relative path, symlink, or `.`
            // segments dedupes to one entry; settings.conf is text, so
            // non-UTF-8 paths are opened but not recorded.
            if path.to_str().is_some() {
                let recent_path =
                    std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                state.settings.remember_recent(recent_path);
                let _ = state.settings.save();
            }
            state.file_len = len;
            state.top_row = 0;
            state.caret = 0;
            state.highlighter = None;
            state.search_results.clear();
            state.search_result_index = 0;
            state.search_results_query = None;
            state.bookmarks.clear();
            state.plugin_annotations.clear();
            state.plugin_inspector_fields.clear();
            state.worker_generation = state.worker_generation.wrapping_add(1);
            configure_adjustment(&state);
            if let Some(label) = &state.title_label {
                label.set_text(&path.display().to_string());
            }
            set_status(
                &state,
                &format!("Opened {} ({})", path.display(), human_size(len)),
            );
        }
        grid.queue_draw();
        self.refresh_inspector();
        self.refresh_result_label();
        self.refresh_plugin_annotations(grid);
        self.rebuild_recents_menu();
        Ok(())
    }

    /// Repopulate the File -> Recents submenu from the persisted list,
    /// most recent first. Entries whose files no longer exist are not
    /// shown. No-op until the menu bar has been built (e.g. in tests
    /// that drive `open_path` without a window).
    fn rebuild_recents_menu(&self) {
        let (menu, recents) = {
            let state = self.inner.borrow();
            let Some(menu) = state.recents_menu.clone() else {
                return;
            };
            (menu, state.settings.existing_recent_files())
        };
        menu.remove_all();
        if recents.is_empty() {
            menu.append_item(&gio::MenuItem::new(Some("(No Recent Files)"), None));
            return;
        }
        for path in &recents {
            let label = path.display().to_string();
            let item = gio::MenuItem::new(Some(&label), Some("win.open-recent"));
            item.set_action_and_target_value(
                Some("win.open-recent"),
                Some(&glib::Variant::from(label.as_str())),
            );
            menu.append_item(&item);
        }
    }

    fn goto(&self, offset: u64, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.file_len == 0 {
            return;
        }
        state.caret = offset.min(state.file_len - 1);
        let row = state.caret / BYTES_PER_ROW as u64;
        let visible = page_rows(&state);
        if row < state.top_row {
            state.top_row = row;
        } else if row >= state.top_row.saturating_add(visible) {
            state.top_row = row.saturating_sub(visible.saturating_sub(1));
        }
        if let Some(adj) = &state.adjustment {
            adj.set_value(state.top_row as f64);
        }
        set_status(
            &state,
            &format!("Offset 0x{:X} ({})", state.caret, state.caret),
        );
        drop(state);
        grid.queue_draw();
        self.refresh_inspector();
        self.refresh_plugin_annotations(grid);
    }

    fn cancel_search(&self) {
        let mut state = self.inner.borrow_mut();
        if let Some(cancel) = state.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
            if let Some(button) = &state.cancel_button {
                button.set_sensitive(false);
            }
            set_status(&state, "Cancellation requested…");
        }
    }

    fn search(
        &self,
        pattern: SearchPattern,
        grid: &HexGrid,
        direction: SearchDirection,
        wrap: bool,
        count_all: bool,
    ) {
        let needle_len = match &pattern {
            SearchPattern::Bytes(bytes) => bytes.len(),
            SearchPattern::Ascii(bytes) => bytes.len(),
        };
        if needle_len == 0 {
            return;
        }
        let (document, caret, generation, cancel) = {
            let mut state = self.inner.borrow_mut();
            let Some(document) = state.document.clone() else {
                set_status(&state, "Open a file before searching");
                return;
            };
            if let Some(old) = state.cancel.take() {
                old.store(true, Ordering::Relaxed);
            }
            let cancel = Arc::new(AtomicBool::new(false));
            state.cancel = Some(cancel.clone());
            state.worker_generation = state.worker_generation.wrapping_add(1);
            if let Some(button) = &state.cancel_button {
                button.set_sensitive(true);
            }
            let total = state.file_len;
            set_status(&state, &format!("Searching 0 / {total} bytes…"));
            (document, state.caret, state.worker_generation, cancel)
        };
        let weak_state = Rc::downgrade(&self.inner);
        let widget = grid.widget.clone();
        let (sender, receiver) = std::sync::mpsc::channel::<SearchProgress>();
        let receiver_cancel = cancel.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(40), move || match receiver
            .try_recv()
        {
            Ok(SearchProgress::Progress(done, total)) => {
                if let Some(inner) = weak_state.upgrade() {
                    let state = inner.borrow();
                    if let Some(status) = &state.status {
                        status.set_text(&format!("Searching {done} / {total} bytes…"));
                    }
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            }
            Ok(SearchProgress::Finished(result)) => {
                if let Some(inner) = weak_state.upgrade() {
                    let handle = AppState { inner };
                    let mut state = handle.inner.borrow_mut();
                    if generation != state.worker_generation {
                        return glib::ControlFlow::Break;
                    }
                    if let Some(button) = &state.cancel_button {
                        button.set_sensitive(false);
                    }
                    state.cancel = None;
                    match result {
                        Ok(SearchCompletion::Found { offset, wrapped }) => {
                            state.caret = offset;
                            state.nibble_high = true;
                            state.highlighter = Some(offset);
                            reveal_offset(&mut state, offset);
                            set_status(
                                &state,
                                &format!(
                                    "Found 0x{:X}{}",
                                    offset,
                                    if wrapped { " (wrapped)" } else { "" }
                                ),
                            );
                        }
                        Ok(SearchCompletion::NotFound) => set_status(&state, "No match"),
                        Ok(SearchCompletion::Count(result)) => {
                            let suffix = if result.truncated {
                                format!(" (first {} shown)", result.hits.len())
                            } else {
                                String::new()
                            };
                            let total = result.hits.len();
                            let shown = if result.count == 0 {
                                "0/0".to_string()
                            } else {
                                format!("1/{total}")
                            };
                            set_status(
                                &state,
                                &format!("{} matches{}{}", result.count, suffix, if total > 0 { " — use Next/Prev to navigate results" } else { "" }),
                            );
                            state.search_results = result.hits.clone();
                            state.search_result_index = 0;
                            state.highlighter = result.hits.first().copied();
                            if let Some(offset) = result.hits.first().copied() {
                                reveal_offset(&mut state, offset);
                            }
                            if let Some(label) = &state.search_result_label {
                                label.set_text(&shown);
                            }
                        }
                        Err(error) if error.contains("cancelled") => {
                            set_status(&state, "Search cancelled")
                        }
                        Err(error) => set_status(&state, &format!("Search error: {error}")),
                    }
                    drop(state);
                    widget.queue_draw();
                    handle.refresh_inspector();
                }
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if receiver_cancel.load(Ordering::Relaxed) {
                    if let Some(inner) = weak_state.upgrade() {
                        let state = inner.borrow();
                        set_status(&state, "Cancelling search…");
                    }
                }
                glib::ControlFlow::Continue
            }
        });
        let progress_sender = sender.clone();
        thread::spawn(move || {
            let result = run_search(
                SearchRequest {
                    document,
                    pattern,
                    caret,
                    direction,
                    wrap,
                    count_all,
                },
                cancel,
                progress_sender,
            );
            let _ = sender.send(SearchProgress::Finished(result));
        });
    }

    fn count_matches(&self, pattern: SearchPattern, query: &str, grid: &HexGrid) {
        self.remember_search(query);
        {
            let mut state = self.inner.borrow_mut();
            state.search_results.clear();
            state.search_result_index = 0;
            state.search_results_query = Some(query.trim().to_string());
        }
        self.refresh_result_label();
        self.search(pattern, grid, SearchDirection::Forward, false, true);
    }

    fn remember_search(&self, query: &str) {
        let mut state = self.inner.borrow_mut();
        let q = query.trim().to_string();
        if q.is_empty() {
            return;
        }
        state.search_history.retain(|entry| entry != &q);
        state.search_history.insert(0, q);
        state.search_history.truncate(20);
        if let Some(combo) = &state.history_combo {
            combo.remove_all();
            for entry in &state.search_history {
                combo.append_text(entry);
            }
            combo.set_active(Some(0));
        }
    }
}

enum SearchProgress {
    Progress(u64, u64),
    Finished(Result<SearchCompletion, String>),
}

fn reveal_offset(state: &mut DocumentState, offset: u64) {
    state.caret = offset.min(state.file_len.saturating_sub(1));
    let row = state.caret / BYTES_PER_ROW as u64;
    let visible = page_rows(state);
    if row < state.top_row {
        state.top_row = row;
    } else if row >= state.top_row.saturating_add(visible) {
        state.top_row = row.saturating_sub(visible.saturating_sub(1));
    }
    if let Some(adjustment) = &state.adjustment {
        adjustment.set_value(state.top_row as f64);
    }
}

/// Wire the vertical adjustment to the grid's top row.
///
/// `Adjustment::set_value` runs `value-changed` handlers synchronously, and the
/// key/goto/reveal paths call it while `AppState::inner` is already mutably
/// borrowed. Re-borrowing there panics inside the GTK signal trampoline (GTK
/// callbacks cannot unwind, so the process aborts). Those call sites have
/// already stored the new `top_row` themselves, so the handler only has to pick
/// up values set by the user dragging the scrollbar and may skip while borrowed.
fn connect_scroll_adjustment(state: &AppState, adjustment: &gtk::Adjustment, grid: &HexGrid) {
    let inner = state.inner.clone();
    let app = state.clone();
    let widget = grid.widget.clone();
    let grid_clone = grid.clone();
    adjustment.connect_value_changed(move |adjustment| {
        let Ok(mut state) = inner.try_borrow_mut() else {
            // `set_value` was called programmatically while the state was
            // borrowed; the caller has already updated `top_row` and will
            // refresh the dependent views itself.
            widget.queue_draw();
            return;
        };
        let new_top = adjustment.value().max(0.0) as u64;
        let changed = state.top_row != new_top;
        state.top_row = new_top;
        drop(state);
        widget.queue_draw();
        if changed {
            app.refresh_plugin_annotations(&grid_clone);
            app.refresh_disassembly_viewport();
        }
    });
}

fn pattern_matches(data: &[u8], at: usize, pattern: &SearchPattern) -> bool {
    match pattern {
        SearchPattern::Ascii(bytes) => data
            .get(at..at.saturating_add(bytes.len()))
            .is_some_and(|slice| slice == bytes),
        SearchPattern::Bytes(bytes) => {
            data.get(at..at.saturating_add(bytes.len()))
                .is_some_and(|slice| {
                    bytes
                        .iter()
                        .zip(slice)
                        .all(|(expected, actual)| expected.is_none_or(|b| b == *actual))
                })
        }
    }
}

fn scan_pattern(
    document: &dyn ByteSource,
    pattern: &SearchPattern,
    from: u64,
    to: u64,
    direction: SearchDirection,
    cancel: &AtomicBool,
    progress: &std::sync::mpsc::Sender<SearchProgress>,
) -> Result<Option<u64>, String> {
    let len = document.len();
    if pattern.is_empty() || from >= to || to > len {
        return Ok(None);
    }
    let needle_len = pattern.len() as u64;
    if to.saturating_sub(from) < needle_len {
        return Ok(None);
    }
    const CHUNK: u64 = 1024 * 1024;
    match direction {
        SearchDirection::Forward => {
            let mut start = from;
            while start + needle_len <= to {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let end = (start + CHUNK + needle_len - 1).min(to);
                let mut bytes = vec![0u8; (end - start) as usize];
                let n = document
                    .read_at(start, &mut bytes)
                    .map_err(|e| e.to_string())?;
                bytes.truncate(n);
                if bytes.len() < needle_len as usize {
                    return Ok(None);
                }
                let last_start = bytes.len() - needle_len as usize;
                for i in 0..=last_start {
                    if pattern_matches(&bytes, i, pattern) {
                        return Ok(Some(start + i as u64));
                    }
                }
                let advance = (end - start).saturating_sub(needle_len - 1).max(1);
                start += advance;
                let _ = progress.send(SearchProgress::Progress(
                    start.saturating_sub(from).min(to - from),
                    to - from,
                ));
            }
        }
        SearchDirection::Backward => {
            let mut end = to;
            while end > from + needle_len - 1 {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let start = end.saturating_sub(CHUNK + needle_len - 1).max(from);
                let mut bytes = vec![0u8; (end - start) as usize];
                let n = document
                    .read_at(start, &mut bytes)
                    .map_err(|e| e.to_string())?;
                bytes.truncate(n);
                if bytes.len() >= needle_len as usize {
                    let mut i = (bytes.len() - needle_len as usize) as isize;
                    while i >= 0 {
                        if pattern_matches(&bytes, i as usize, pattern) {
                            return Ok(Some(start + i as u64));
                        }
                        i -= 1;
                    }
                }
                let advance = end
                    .saturating_sub(start)
                    .saturating_sub(needle_len - 1)
                    .max(1);
                end -= advance;
                let _ = progress.send(SearchProgress::Progress(
                    to.saturating_sub(end).min(to - from),
                    to - from,
                ));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
fn locate_pattern_in_bytes(
    data: &[u8],
    pattern: &SearchPattern,
    caret: usize,
    direction: SearchDirection,
    wrap: bool,
) -> Option<(usize, bool)> {
    match direction {
        SearchDirection::Forward => {
            let start = caret.saturating_add(1);
            if start <= data.len() {
                if let Some(offset) =
                    (start..data.len()).find(|&at| pattern_matches(data, at, pattern))
                {
                    return Some((offset, false));
                }
            }
            if wrap {
                (0..=caret.min(data.len()))
                    .find(|&at| pattern_matches(data, at, pattern))
                    .map(|at| (at, true))
            } else {
                None
            }
        }
        SearchDirection::Backward => {
            let start = caret.min(data.len());
            if start > 0 {
                if let Some(offset) = (0..start)
                    .rev()
                    .find(|&at| pattern_matches(data, at, pattern))
                {
                    return Some((offset, false));
                }
            }
            if wrap {
                (start..data.len())
                    .rev()
                    .find(|&at| pattern_matches(data, at, pattern))
                    .map(|at| (at, true))
            } else {
                None
            }
        }
    }
}

struct SearchRequest {
    document: Arc<std::sync::Mutex<EditableDocument>>,
    pattern: SearchPattern,
    caret: u64,
    direction: SearchDirection,
    wrap: bool,
    count_all: bool,
}

fn run_search(
    request: SearchRequest,
    cancel: Arc<AtomicBool>,
    progress: std::sync::mpsc::Sender<SearchProgress>,
) -> Result<SearchCompletion, String> {
    let SearchRequest {
        document,
        pattern,
        caret,
        direction,
        wrap,
        count_all,
    } = request;
    let document = document
        .lock()
        .map_err(|_| "document lock poisoned".to_string())?;
    let len = document.len();
    if len == 0 {
        return Ok(SearchCompletion::NotFound);
    }
    if count_all
        && matches!(pattern, SearchPattern::Bytes(ref parts) if parts.iter().all(Option::is_some))
    {
        if let SearchPattern::Bytes(parts) = &pattern {
            let literal: Vec<u8> = parts.iter().map(|b| b.unwrap()).collect();
            let progress_sender = progress.clone();
            let result = SearchEngine::with_threads(2)
                .count_all_document(
                    &*document,
                    &literal,
                    0,
                    SEARCH_RESULT_CAP,
                    &cancel,
                    move |done, total| {
                        let _ = progress_sender.send(SearchProgress::Progress(done, total));
                    },
                )
                .map_err(|e| e.to_string())?;
            return Ok(SearchCompletion::Count(result));
        }
    }
    if count_all {
        let mut result = hexcore::FindAll {
            hits: Vec::new(),
            count: 0,
            truncated: false,
            bytes_scanned: 0,
            elapsed_ns: 0,
            progress_bytes: 0,
            cancelled: false,
        };
        let mut offset = 0u64;
        while offset < len {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                break;
            }
            let end = (offset + 1024 * 1024).min(len);
            let mut bytes = vec![0u8; (end - offset) as usize];
            let n = document
                .read_at(offset, &mut bytes)
                .map_err(|e| e.to_string())?;
            bytes.truncate(n);
            for i in 0..bytes.len() {
                if pattern_matches(&bytes, i, &pattern) {
                    result.count += 1;
                    if result.hits.len() < SEARCH_RESULT_CAP {
                        result.hits.push(offset + i as u64);
                    } else {
                        result.truncated = true;
                    }
                }
            }
            offset = end;
            result.progress_bytes = offset;
            let _ = progress.send(SearchProgress::Progress(offset, len));
        }
        result.bytes_scanned = result.progress_bytes;
        return Ok(SearchCompletion::Count(result));
    }
    let start = match direction {
        SearchDirection::Forward => caret.saturating_add(1),
        SearchDirection::Backward => caret.min(len),
    };
    let end = match direction {
        SearchDirection::Forward => len,
        SearchDirection::Backward => caret.min(len),
    };
    if let Some(offset) = scan_pattern(
        &*document, &pattern, start, end, direction, &cancel, &progress,
    )? {
        return Ok(SearchCompletion::Found {
            offset,
            wrapped: false,
        });
    }
    if wrap && !cancel.load(Ordering::Relaxed) {
        let (wrap_from, wrap_to, wrap_dir) = match direction {
            SearchDirection::Forward => (0, caret.min(len), SearchDirection::Forward),
            SearchDirection::Backward => (
                caret.saturating_add(1).min(len),
                len,
                SearchDirection::Backward,
            ),
        };
        if let Some(offset) = scan_pattern(
            &*document, &pattern, wrap_from, wrap_to, wrap_dir, &cancel, &progress,
        )? {
            return Ok(SearchCompletion::Found {
                offset,
                wrapped: true,
            });
        }
    }
    if cancel.load(Ordering::Relaxed) {
        Err("cancelled".into())
    } else {
        Ok(SearchCompletion::NotFound)
    }
}

impl SearchPattern {
    fn len(&self) -> usize {
        match self {
            Self::Bytes(b) => b.len(),
            Self::Ascii(b) => b.len(),
        }
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn row_count(len: u64) -> u64 {
    len.div_ceil(BYTES_PER_ROW as u64)
}

fn visible_rows_from_height(height: i32) -> u64 {
    ((height as f32 - TOP_PAD).max(ROW_HEIGHT) / ROW_HEIGHT).floor() as u64
}

fn page_rows(state: &DocumentState) -> u64 {
    state.visible_rows.max(1)
}

/// Reconfigure the vertical adjustment with the page size clamped to the
/// total row count. GTK asserts `lower + page_size <= upper`; tiny/empty
/// documents previously configured a 1-row upper with a full-page size.
fn configure_adjustment(state: &DocumentState) {
    let Some(adjustment) = &state.adjustment else {
        return;
    };
    let upper = row_count(state.file_len).max(1) as f64;
    let page = (page_rows(state) as f64).min(upper);
    let value = (state.top_row as f64).min((upper - page).max(0.0));
    adjustment.configure(value, 0.0, upper, 1.0, page, page);
}

fn shift_bookmarks(
    bookmarks: &mut Vec<u64>,
    start: u64,
    removed: u64,
    inserted: u64,
    new_len: u64,
) {
    if new_len == 0 {
        bookmarks.clear();
        return;
    }
    let last = new_len as i128 - 1;
    let removed_end = start.saturating_add(removed);
    let delta = inserted as i128 - removed as i128;
    bookmarks.retain_mut(|bookmark| {
        let offset = *bookmark;
        if offset < start {
            true
        } else if removed == 0 {
            *bookmark = (offset as i128 + inserted as i128).min(last).max(0) as u64;
            true
        } else if offset >= removed_end {
            *bookmark = (offset as i128 + delta).clamp(0, last) as u64;
            true
        } else {
            false
        }
    });
    bookmarks.sort_unstable();
    bookmarks.dedup();
}

impl AppState {
    fn scroll_pages(&self, direction: f64, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.file_len == 0 {
            return;
        }
        let page = page_rows(&state).max(1);
        let total_rows = row_count(state.file_len);
        let max_top = total_rows.saturating_sub(page);
        if direction < 0.0 {
            state.top_row = state.top_row.saturating_sub(page);
        } else if direction > 0.0 {
            state.top_row = state.top_row.saturating_add(page).min(max_top);
        } else {
            return;
        }
        if let Some(adj) = &state.adjustment {
            adj.set_value(state.top_row as f64);
        }
        drop(state);
        grid.widget.queue_draw();
        // The adjustment callback skips while `inner` is borrowed, so refresh
        // the viewport-anchored disassembly window explicitly here.
        self.refresh_disassembly_viewport();
    }

    fn refresh_inspector(&self) {
        self.refresh_inspector_with_plugins();
        self.refresh_disassembly();
    }

    fn refresh_inspector_with_plugins(&self) {
        let (document, caret, file_len, inspector_label, bookmarks, bookmarks_label, bookmark_hint, plugin_fields, path, selection, plugins) = {
            let state = self.inner.borrow();
            (
                state.document.clone(),
                state.caret,
                state.file_len,
                state.inspector_label.clone(),
                state.bookmarks.clone(),
                state.bookmarks_label.clone(),
                bookmark_shortcut_hint(&state.settings),
                state.plugin_inspector_fields.clone(),
                state.path.clone(),
                selection_range(&state),
                state.plugin_manager.enabled_with_capability("inspect"),
            )
        };
        let mut text = inspector_text(document.as_ref(), caret, file_len);
        if !plugin_fields.is_empty() {
            text.push_str("\n--- Plugin ---\n");
            for field in &plugin_fields {
                text.push_str(&format!("{}: {}\n", field.label, field.value));
            }
        }
        if let Some(label) = inspector_label {
            label.set_text(&text);
        }
        let btext = bookmarks_text(&bookmarks, caret, &bookmark_hint);
        if let Some(label) = bookmarks_label {
            label.set_text(&btext);
        }

        if plugins.is_empty() || file_len == 0 {
            let mut st = self.inner.borrow_mut();
            if st.plugin_inspector_fields != plugin_fields && plugins.is_empty() {
                // nothing
            }
            if plugins.is_empty() && !st.plugin_inspector_fields.is_empty() {
                st.plugin_inspector_fields.clear();
            }
            return;
        }

        let generation = {
            let mut st = self.inner.borrow_mut();
            st.plugin_inspector_generation = st.plugin_inspector_generation.wrapping_add(1);
            st.plugin_inspector_generation
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<plugin::InspectorField>, String>>();
        thread::spawn(move || {
            let mut out = Vec::new();
            for p in plugins {
                match p.inspect(path.as_deref(), caret, file_len, selection) {
                    Ok(mut fields) => out.append(&mut fields),
                    Err(err) => out.push(plugin::InspectorField {
                        label: p.manifest.name.clone(),
                        value: format!("error: {err}"),
                    }),
                }
            }
            let _ = tx.send(Ok(out));
        });

        let app = self.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(fields)) => {
                    let mut st = app.inner.borrow_mut();
                    if st.plugin_inspector_generation != generation {
                        return glib::ControlFlow::Break;
                    }
                    st.plugin_inspector_fields = fields;
                    // Re-render inspector with new plugin fields without spawning another fetch.
                    let text = inspector_text(st.document.as_ref(), st.caret, st.file_len);
                    let mut full = text;
                    if !st.plugin_inspector_fields.is_empty() {
                        full.push_str("\n--- Plugin ---\n");
                        for field in &st.plugin_inspector_fields {
                            full.push_str(&format!("{}: {}\n", field.label, field.value));
                        }
                    }
                    if let Some(label) = &st.inspector_label {
                        label.set_text(&full);
                    }
                    glib::ControlFlow::Break
                }
                Ok(Err(_)) => glib::ControlFlow::Break,
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn refresh_plugin_annotations(&self, grid: &HexGrid) {
        let (path, top_row, visible_rows, file_len, plugins) = {
            let state = self.inner.borrow();
            (
                state.path.clone(),
                state.top_row,
                state.visible_rows,
                state.file_len,
                state.plugin_manager.enabled_with_capability("annotations"),
            )
        };
        if plugins.is_empty() || file_len == 0 {
            let mut st = self.inner.borrow_mut();
            if !st.plugin_annotations.is_empty() {
                st.plugin_annotations.clear();
                drop(st);
                grid.queue_draw();
            }
            return;
        }
        let start = top_row.saturating_mul(BYTES_PER_ROW as u64);
        let end = top_row
            .saturating_add(visible_rows.saturating_add(4))
            .saturating_mul(BYTES_PER_ROW as u64)
            .min(file_len.saturating_sub(1));
        let generation = {
            let mut st = self.inner.borrow_mut();
            st.plugin_annotation_generation = st.plugin_annotation_generation.wrapping_add(1);
            st.plugin_annotation_generation
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<PluginAnnotation>, String>>();
        thread::spawn(move || {
            let mut out = Vec::new();
            for p in plugins {
                match p.get_annotations(path.as_deref(), start, end) {
                    Ok(mut anns) => out.append(&mut anns),
                    Err(_) => {
                        // ignore annotation fetch errors for rendering; inspector shows errors.
                    }
                }
            }
            let _ = tx.send(Ok(out));
        });
        let app = self.clone();
        let grid = grid.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(annotations)) => {
                    let mut st = app.inner.borrow_mut();
                    if st.plugin_annotation_generation != generation {
                        return glib::ControlFlow::Break;
                    }
                    // Merge: keep annotations outside the refreshed range, replace inside.
                    st.plugin_annotations.retain(|k, _| *k < start || *k > end);
                    for ann in annotations {
                        let comment = if !ann.comment.is_empty() { ann.comment } else { ann.label };
                        if !comment.is_empty() {
                            st.plugin_annotations.insert(ann.offset, comment);
                        }
                    }
                    drop(st);
                    grid.queue_draw();
                    glib::ControlFlow::Break
                }
                Ok(Err(_)) => glib::ControlFlow::Break,
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn refresh_result_label(&self) {
        let state = self.inner.borrow();
        let text = if state.search_results.is_empty() {
            "0/0".to_string()
        } else {
            format!("{}/{}", state.search_result_index + 1, state.search_results.len())
        };
        if let Some(label) = &state.search_result_label {
            label.set_text(&text);
        }
    }

    fn toggle_bookmark(&self) {
        let mut state = self.inner.borrow_mut();
        if state.file_len == 0 {
            set_status(&state, "Open a file before bookmarking");
            return;
        }
        let caret = state.caret;
        if let Some(pos) = state.bookmarks.iter().position(|&o| o == caret) {
            state.bookmarks.remove(pos);
            set_status(&state, &format!("Bookmark removed at 0x{caret:X}"));
        } else {
            state.bookmarks.push(caret);
            state.bookmarks.sort_unstable();
            state.bookmarks.dedup();
            set_status(&state, &format!("Bookmark added at 0x{caret:X}"));
        }
        drop(state);
        self.refresh_inspector();
    }

    fn goto_bookmark(&self, direction: SearchDirection, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.bookmarks.is_empty() {
            set_status(&state, "No bookmarks");
            return;
        }
        let caret = state.caret;
        let target = match direction {
            SearchDirection::Forward => state
                .bookmarks
                .iter()
                .copied()
                .find(|&o| o > caret)
                .or_else(|| state.bookmarks.first().copied()),
            SearchDirection::Backward => state
                .bookmarks
                .iter()
                .copied()
                .rev()
                .find(|&o| o < caret)
                .or_else(|| state.bookmarks.last().copied()),
        };
        if let Some(offset) = target {
            reveal_offset(&mut state, offset);
            let idx = state.bookmarks.iter().position(|&o| o == offset).unwrap_or(0) + 1;
            let total = state.bookmarks.len();
            set_status(&state, &format!("Bookmark {idx}/{total} at 0x{offset:X}"));
        }
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
    }

    fn clear_bookmarks(&self) {
        let mut state = self.inner.borrow_mut();
        state.bookmarks.clear();
        set_status(&state, "Bookmarks cleared");
        drop(state);
        self.refresh_inspector();
    }

    fn goto_search_result(&self, direction: SearchDirection, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.search_results.is_empty() {
            return;
        }
        let total = state.search_results.len();
        state.search_result_index = match direction {
            SearchDirection::Forward => (state.search_result_index + 1) % total,
            SearchDirection::Backward => {
                if state.search_result_index == 0 { total - 1 } else { state.search_result_index - 1 }
            }
        };
        let offset = state.search_results[state.search_result_index];
        state.highlighter = Some(offset);
        reveal_offset(&mut state, offset);
        let idx = state.search_result_index + 1;
        set_status(&state, &format!("Match {idx}/{total} at 0x{offset:X}"));
        let label_text = format!("{idx}/{total}");
        let label = state.search_result_label.clone();
        drop(state);
        if let Some(label) = label {
            label.set_text(&label_text);
        }
        grid.widget.queue_draw();
        self.refresh_inspector();
    }

    fn has_search_results_for(&self, query: &str) -> bool {
        let state = self.inner.borrow();
        !state.search_results.is_empty()
            && state
                .search_results_query
                .as_deref()
                .is_some_and(|q| q == query.trim())
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn set_status(state: &DocumentState, text: &str) {
    if let Some(status) = &state.status {
        status.set_text(text);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PasteAction {
    /// Replace `remove_len` bytes at `offset` with the first `insert_len`
    /// clipboard bytes (`remove_len == 0` is a pure insertion).
    Replace {
        offset: u64,
        remove_len: u64,
        insert_len: usize,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PastePlan {
    Apply(PasteAction),
    AskOverflow {
        start: u64,
        selection_len: u64,
        clipboard_len: usize,
    },
}

fn plan_paste(
    file_len: u64,
    selection: Option<(u64, u64)>,
    caret: u64,
    clipboard_len: usize,
    warning_enabled: bool,
    insert_after_default: bool,
) -> Result<PastePlan, String> {
    if clipboard_len == 0 {
        return Err("Clipboard does not contain hex bytes".into());
    }
    if let Some((a, b)) = selection {
        if file_len == 0 || b >= file_len || a > b {
            return Err("Selection is out of range".into());
        }
        let selection_len = b - a + 1;
        let clipboard_u64 = clipboard_len as u64;
        if clipboard_u64 <= selection_len {
            // Short/equal clipboard: overwrite only that prefix of the
            // selection and stop; the remaining selected bytes are untouched.
            return Ok(PastePlan::Apply(PasteAction::Replace {
                offset: a,
                remove_len: clipboard_u64,
                insert_len: clipboard_len,
            }));
        }
        if warning_enabled {
            return Ok(PastePlan::AskOverflow {
                start: a,
                selection_len,
                clipboard_len,
            });
        }
        let insert_len = if insert_after_default {
            clipboard_len
        } else {
            selection_len as usize
        };
        return Ok(PastePlan::Apply(PasteAction::Replace {
            offset: a,
            remove_len: selection_len,
            insert_len,
        }));
    }
    // No selection: insert before the byte at the caret (or at 0 in an empty
    // document). Inserting at file_len is also valid for an empty file.
    let offset = caret.min(file_len);
    if offset > file_len {
        return Err("Caret is out of range".into());
    }
    Ok(PastePlan::Apply(PasteAction::Replace {
        offset,
        remove_len: 0,
        insert_len: clipboard_len,
    }))
}

fn resolve_overflow_action(
    start: u64,
    selection_len: u64,
    clipboard_len: usize,
    insert_after: bool,
) -> PasteAction {
    PasteAction::Replace {
        offset: start,
        remove_len: selection_len,
        insert_len: if insert_after {
            clipboard_len
        } else {
            selection_len as usize
        },
    }
}

fn selection_range(state: &DocumentState) -> Option<(u64, u64)> {
    let anchor = state.selection_anchor?;
    let a = anchor.min(state.caret);
    let b = anchor.max(state.caret);
    Some((a, b))
}

fn parse_hex_bytes(text: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != ':' )
        .collect();
    let cleaned = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
        .unwrap_or(&cleaned)
        .to_string();
    if cleaned.is_empty() {
        return Err("Clipboard does not contain hex bytes".into());
    }
    if cleaned.len() % 2 != 0 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Clipboard does not contain valid hex bytes".into());
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for pair in cleaned.as_bytes().chunks_exact(2) {
        let pair = std::str::from_utf8(pair).map_err(|_| "Invalid hex bytes".to_string())?;
        out.push(u8::from_str_radix(pair, 16).map_err(|_| "Invalid hex bytes".to_string())?);
    }
    Ok(out)
}

fn format_hex_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{b:02X}"));
    }
    s
}

fn read_bytes_at(document: &Arc<std::sync::Mutex<EditableDocument>>, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let Ok(doc) = document.lock() else {
        return Vec::new();
    };
    let n = doc.read_at(offset, &mut buf).unwrap_or(0);
    buf.truncate(n);
    buf
}

fn inspector_text(document: Option<&Arc<std::sync::Mutex<EditableDocument>>>, caret: u64, file_len: u64) -> String {
    let Some(document) = document else {
        return "No file open".to_string();
    };
    if file_len == 0 {
        return "Empty file (0 bytes)".to_string();
    }
    let bytes = read_bytes_at(document, caret, 8);
    let Some(b0) = bytes.first().copied() else {
        return format!("Offset:  0x{caret:X} ({caret})\nByte:    (unavailable)");
    };
    let mut out = String::new();
    out.push_str(&format!("Offset:  0x{caret:X} ({caret})\n"));
    out.push_str(&format!("Byte:    0x{b0:02X}  {b0:>3}  {b0:08b}\n"));
    out.push_str(&format!("Signed8: {}\n", b0 as i8));
    let ascii = if (0x20..=0x7E).contains(&b0) { b0 as char } else { '.' };
    out.push_str(&format!("ASCII:   '{ascii}'\n"));
    if bytes.len() >= 2 {
        let le = u16::from_le_bytes([bytes[0], bytes[1]]);
        let be = u16::from_be_bytes([bytes[0], bytes[1]]);
        out.push_str(&format!("u16 LE:  {le} (0x{le:04X})\n"));
        out.push_str(&format!("u16 BE:  {be} (0x{be:04X})\n"));
        out.push_str(&format!("i16 LE:  {}\n", le as i16));
        out.push_str(&format!("i16 BE:  {}\n", be as i16));
    }
    if bytes.len() >= 4 {
        let arr: [u8; 4] = bytes[0..4].try_into().unwrap();
        let le = u32::from_le_bytes(arr);
        let be = u32::from_be_bytes(arr);
        out.push_str(&format!("u32 LE:  {le} (0x{le:08X})\n"));
        out.push_str(&format!("u32 BE:  {be} (0x{be:08X})\n"));
        out.push_str(&format!("i32 LE:  {}\n", le as i32));
        out.push_str(&format!("i32 BE:  {}\n", be as i32));
    }
    if bytes.len() >= 8 {
        let arr: [u8; 8] = bytes[0..8].try_into().unwrap();
        let le = u64::from_le_bytes(arr);
        let be = u64::from_be_bytes(arr);
        out.push_str(&format!("u64 LE:  {le} (0x{le:016X})\n"));
        out.push_str(&format!("u64 BE:  {be} (0x{be:016X})\n"));
        out.push_str(&format!("i64 LE:  {}\n", le as i64));
        out.push_str(&format!("i64 BE:  {}", be as i64));
    }
    out
}

fn bookmarks_text(bookmarks: &[u64], caret: u64, hint: &str) -> String {
    if bookmarks.is_empty() {
        return format!("No bookmarks.\n{hint}");
    }
    let mut out = String::new();
    for (i, &offset) in bookmarks.iter().enumerate() {
        let marker = if offset == caret { '>' } else { ' ' };
        out.push_str(&format!("{marker} {:>2}. 0x{:X} ({})\n", i + 1, offset, offset));
    }
    out.push_str(hint);
    out
}

/// Assembled instruction bytes for the caret line, pending application.
#[derive(Clone, Debug)]
struct PreparedInstructionEdit {
    offset: u64,
    remove_len: u64,
    bytes: Vec<u8>,
    epoch: u64,
}

impl PreparedInstructionEdit {
    /// Number of trailing old-instruction bytes that a shorter encoding would
    /// leave empty and that can be filled with NOP (`0x90`).
    fn padding_len(&self) -> usize {
        (self.remove_len as usize).saturating_sub(self.bytes.len())
    }

    fn needs_nop_padding(&self) -> bool {
        self.padding_len() > 0
    }

    fn final_bytes(&self, pad_with_nops: bool) -> Vec<u8> {
        let mut bytes = self.bytes.clone();
        if pad_with_nops && self.needs_nop_padding() {
            bytes.resize(self.remove_len as usize, 0x90);
        }
        bytes
    }
}

/// One rendered disassembly line in the pane.
#[derive(Clone, Debug)]
struct DisasmLine {
    offset: u64,
    len: usize,
    flow: FlowControl,
    target: Option<u64>,
    /// Rendered instruction text without the address/bytes columns, used to
    /// prefill the edit-instruction dialog.
    asm: String,
    text: String,
}

fn disasm_line(inst: &DecodedInstruction) -> DisasmLine {
    let bytes = inst
        .bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    let asm = if inst.invalid {
        String::new()
    } else if inst.operands.is_empty() {
        inst.mnemonic.clone()
    } else {
        format!("{} {}", inst.mnemonic, inst.operands)
    };
    let text = if inst.invalid {
        format!(
            "{:08X}  {:<width$}  (bad)",
            inst.offset,
            bytes,
            width = DISASM_BYTES_COL_WIDTH
        )
    } else {
        format!(
            "{:08X}  {:<width$}  {}",
            inst.offset,
            bytes,
            asm,
            width = DISASM_BYTES_COL_WIDTH
        )
    };
    DisasmLine {
        offset: inst.offset,
        len: inst.len,
        flow: inst.flow,
        target: inst.target,
        asm,
        text,
    }
}

fn bitness_code(bitness: Option<Bitness>) -> u8 {
    match bitness {
        Some(Bitness::Bits16) => 16,
        Some(Bitness::Bits32) => 32,
        Some(Bitness::Bits64) => 64,
        None => 0,
    }
}

fn syntax_code(syntax: Syntax) -> u8 {
    match syntax {
        Syntax::Nasm => 0,
        Syntax::Intel => 1,
        Syntax::Gas => 2,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DisasmSync {
    Caret,
    Viewport,
}

/// Find the instruction line containing `offset`, falling back to the last
/// line that starts at or before it (for positions past the decoded bytes).
fn disasm_line_index(lines: &[DisasmLine], offset: u64) -> Option<usize> {
    if lines.is_empty() {
        return None;
    }
    if let Some(index) = lines
        .iter()
        .position(|l| offset >= l.offset && offset < l.offset + l.len as u64)
    {
        return Some(index);
    }
    lines.partition_point(|l| l.offset <= offset).checked_sub(1)
}

impl AppState {
    /// Decode (or re-centre) the disassembly pane for the current caret.
    fn refresh_disassembly(&self) {
        self.refresh_disassembly_with(DisasmSync::Caret);
    }

    /// Decode the disassembly pane for the visible hex viewport (hex scroll).
    fn refresh_disassembly_viewport(&self) {
        self.refresh_disassembly_with(DisasmSync::Viewport);
    }

    /// Decode the visible window starting at the first visible hex row.
    ///
    /// Runs off the GTK main thread: reads live document bytes via `read_at`,
    /// auto-detects bitness from the ELF/PE header when no override is set,
    /// decodes at most `DISASM_WINDOW_BYTES` bytes, and applies the result
    /// through a `glib::timeout_add_local` poll guarded by `disasm_generation`.
    /// `sync` decides whether the pane follows the caret or restarts at the
    /// viewport's first row.
    fn refresh_disassembly_with(&self, sync: DisasmSync) {
        let (document, caret, file_len, top_row, enabled, widget, epoch, syntax, bitness_override) = {
            let state = self.inner.borrow();
            (
                state.document.clone(),
                state.caret,
                state.file_len,
                state.top_row,
                state.disasm_enabled,
                state.disasm_widget.clone(),
                state.document_epoch,
                state.disasm_syntax,
                state.disasm_bitness_override,
            )
        };
        let Some(widget) = widget else {
            return;
        };
        // Cancel any in-flight decode. Every request increments the generation,
        // including cache hits, so a stale worker can never repopulate the
        // pane after a newer request has been served from cache.
        let generation = {
            let mut st = self.inner.borrow_mut();
            st.disasm_generation = st.disasm_generation.wrapping_add(1);
            st.disasm_generation
        };
        if !enabled || file_len == 0 || document.is_none() {
            let mut st = self.inner.borrow_mut();
            st.disasm_lines.clear();
            st.disasm_cache = None;
            st.disasm_top_line = 0;
            if let Some(label) = &st.disasm_label {
                label.set_text("");
            }
            if let Some(adj) = &st.disasm_adjustment {
                adj.configure(0.0, 0.0, 1.0, 1.0, 1.0, 1.0);
            }
            drop(st);
            widget.queue_draw();
            return;
        }

        let start = top_row
            .saturating_mul(BYTES_PER_ROW as u64)
            .min(file_len.saturating_sub(1));
        let end = start.saturating_add(DISASM_WINDOW_BYTES).min(file_len);
        let bcode = bitness_code(bitness_override);
        let scode = syntax_code(syntax);

        let cached = {
            let st = self.inner.borrow();
            matches!(
                st.disasm_cache,
                Some((e, s, en, b, sy))
                    if e == epoch
                        && s == start
                        && en == end
                        && b == bcode
                        && sy == scode
                        && !st.disasm_lines.is_empty()
            )
        };
        if cached {
            match sync {
                DisasmSync::Caret => self.disasm_ensure_caret_visible(caret),
                DisasmSync::Viewport => self.disasm_set_top(0),
            }
            return;
        }

        let (tx, rx) =
            std::sync::mpsc::channel::<Result<(Vec<DisasmLine>, String, Bitness), String>>();
        let doc = document.expect("file open implies document");
        thread::spawn(move || {
            let result = (|| -> Result<(Vec<DisasmLine>, String, Bitness), String> {
                let mut header = [0u8; 64];
                let header_len = {
                    let d = doc.lock().map_err(|_| "document lock poisoned".to_string())?;
                    d.read_at(0, &mut header).map_err(|e| e.to_string())?
                };
                let detected = hexdisasm::detect(&header[..header_len]);
                let bitness = bitness_override
                    .or_else(|| detected.map(|d| d.bitness))
                    .unwrap_or(Bitness::Bits64);
                let mut bytes = vec![0u8; (end - start) as usize];
                let n = {
                    let d = doc.lock().map_err(|_| "document lock poisoned".to_string())?;
                    d.read_at(start, &mut bytes).map_err(|e| e.to_string())?
                };
                bytes.truncate(n);
                let insts = hexdisasm::disassemble(&bytes, start, bitness, syntax);
                let lines: Vec<DisasmLine> = insts.iter().map(disasm_line).collect();
                let name = match bitness {
                    Bitness::Bits16 => "x86-16",
                    Bitness::Bits32 => "x86-32",
                    Bitness::Bits64 => "x86-64",
                };
                let mode = match (bitness_override, detected) {
                    (Some(_), _) => "manual",
                    (None, Some(d)) => match d.format {
                        Format::Elf => "auto ELF",
                        Format::Pe => "auto PE",
                    },
                    (None, None) => "default",
                };
                let summary = format!("{name} ({mode}) · {} instructions", lines.len());
                Ok((lines, summary, bitness))
            })();
            let _ = tx.send(result);
        });
        if let Some(label) = &self.inner.borrow().disasm_label {
            label.set_text("Decoding…");
        }

        let app = self.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok((lines, summary, effective_bitness))) => {
                    let current_caret = {
                        let mut st = app.inner.borrow_mut();
                        if st.disasm_generation != generation {
                            return glib::ControlFlow::Break;
                        }
                        st.disasm_lines = lines;
                        st.disasm_effective_bitness = effective_bitness;
                        st.disasm_cache = Some((epoch, start, end, bcode, scode));
                        if let Some(label) = &st.disasm_label {
                            label.set_text(&summary);
                        }
                        st.caret
                    };
                    match sync {
                        DisasmSync::Caret => app.disasm_recenter(current_caret),
                        DisasmSync::Viewport => app.disasm_set_top(0),
                    }
                    glib::ControlFlow::Break
                }
                Ok(Err(err)) => {
                    let st = app.inner.borrow();
                    if st.disasm_generation != generation {
                        return glib::ControlFlow::Break;
                    }
                    if let Some(label) = &st.disasm_label {
                        label.set_text(&format!("disassembly: {err}"));
                    }
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn disasm_page_lines(&self, widget: &DisasmWidget) -> u64 {
        (widget.height().max(0) as f32 / DISASM_LINE_HEIGHT)
            .floor()
            .max(1.0) as u64
    }

    /// Set the first visible disassembly line and update the pane scrollbar.
    fn disasm_set_top(&self, top: u64) {
        let (line_count, widget, adjustment) = {
            let st = self.inner.borrow();
            (
                st.disasm_lines.len() as u64,
                st.disasm_widget.clone(),
                st.disasm_adjustment.clone(),
            )
        };
        let Some(widget) = widget else { return };
        let page = self.disasm_page_lines(&widget);
        let upper = line_count.max(1) as f64;
        let p = (page as f64).min(upper);
        let value = (top as f64).min((upper - p).max(0.0));
        {
            let mut st = self.inner.borrow_mut();
            st.disasm_top_line = value as u64;
        }
        if let Some(adj) = &adjustment {
            adj.configure(value, 0.0, upper, 1.0, p, p);
        }
        widget.queue_draw();
    }

    /// Centre the disassembly view on the instruction containing `caret`.
    fn disasm_recenter(&self, caret: u64) {
        let idx = {
            let st = self.inner.borrow();
            disasm_line_index(&st.disasm_lines, caret)
        };
        let Some(idx) = idx else {
            self.disasm_set_top(0);
            return;
        };
        let Some(widget) = self.inner.borrow().disasm_widget.clone() else {
            return;
        };
        let page = self.disasm_page_lines(&widget);
        self.disasm_set_top((idx as u64).saturating_sub(page / 2));
    }

    /// Keep the caret's instruction visible without moving the view when it
    /// already is (caret movement inside a cached decode window).
    fn disasm_ensure_caret_visible(&self, caret: u64) {
        let (widget, idx, top) = {
            let st = self.inner.borrow();
            (
                st.disasm_widget.clone(),
                disasm_line_index(&st.disasm_lines, caret),
                st.disasm_top_line,
            )
        };
        let Some(widget) = widget else { return };
        let Some(idx) = idx else {
            widget.queue_draw();
            return;
        };
        let page = self.disasm_page_lines(&widget);
        let idx = idx as u64;
        if idx < top || idx >= top.saturating_add(page) {
            self.disasm_set_top(idx.saturating_sub(page / 2));
        } else {
            widget.queue_draw();
        }
    }

    /// Scroll the disassembly pane by `direction` pages (mouse wheel).
    fn disasm_scroll_pages(&self, direction: f64) {
        let adjustment = {
            let st = self.inner.borrow();
            st.disasm_adjustment.clone()
        };
        let Some(adj) = adjustment else { return };
        let line_count = {
            let st = self.inner.borrow();
            st.disasm_lines.len() as f64
        };
        if line_count == 0.0 {
            return;
        }
        let page = adj.page_size().max(1.0);
        let max_top = (line_count - page).max(0.0);
        let next = if direction < 0.0 {
            (adj.value() - page).max(0.0)
        } else if direction > 0.0 {
            (adj.value() + page).min(max_top)
        } else {
            return;
        };
        adj.set_value(next);
    }

    /// Move the hex caret to `offset` and reveal it (click in the disassembly).
    fn disasm_follow_caret(&self, offset: u64) {
        let mut st = self.inner.borrow_mut();
        if st.file_len == 0 {
            return;
        }
        st.caret = offset.min(st.file_len - 1);
        st.selection_anchor = None;
        let row = st.caret / BYTES_PER_ROW as u64;
        let visible = page_rows(&st);
        if row < st.top_row {
            st.top_row = row;
        } else if row >= st.top_row.saturating_add(visible) {
            st.top_row = row.saturating_sub(visible.saturating_sub(1));
        }
        if let Some(adj) = &st.adjustment {
            adj.set_value(st.top_row as f64);
        }
        set_status(&st, &format!("Offset 0x{:X} ({})", st.caret, st.caret));
        drop(st);
        if let Some(w) = self.inner.borrow().grid_widget.clone() {
            w.queue_draw();
        }
        self.refresh_inspector();
    }

    /// Line index of the instruction currently containing the caret.
    fn disasm_line_index_for_caret(&self) -> usize {
        let st = self.inner.borrow();
        let caret = st.caret;
        st.disasm_lines
            .iter()
            .position(|l| caret >= l.offset && caret < l.offset + l.len as u64)
            .unwrap_or(0)
    }

    /// Follow a direct branch/call to its target (Enter in the disassembly).
    fn disasm_follow_target(&self, line_index: usize) {
        let line = {
            let st = self.inner.borrow();
            st.disasm_lines.get(line_index).cloned()
        };
        if let Some(line) = line {
            if matches!(
                line.flow,
                FlowControl::Branch | FlowControl::ConditionalBranch | FlowControl::Call
            ) {
                if let Some(target) = line.target {
                    self.disasm_follow_caret(target);
                }
            }
        }
    }
}

impl AppState {
    fn selection_or_caret(&self) -> Option<(u64, u64)> {
        let state = self.inner.borrow();
        if state.file_len == 0 {
            return None;
        }
        Some(selection_range(&state).unwrap_or((state.caret, state.caret)))
    }

    fn copy_selection_to_clipboard(&self, widget: &HexGridWidget) -> Result<usize, String> {
        let (start, end) = self.selection_or_caret().ok_or("Open a file first")?;
        let len = (end - start + 1) as usize;
        let mut buf = vec![0u8; len];
        let state = self.inner.borrow();
        let document = state.document.clone().ok_or("Open a file first")?;
        drop(state);
        let doc = document.lock().map_err(|_| "Document lock poisoned".to_string())?;
        let read = doc.read_at(start, &mut buf).map_err(|e| e.to_string())?;
        buf.truncate(read);
        let text = format_hex_bytes(&buf);
        widget.clipboard().set_text(&text);
        Ok(buf.len())
    }

    fn apply_plugin_invocation_result(&self, result: PluginInvocationResult, grid: &HexGrid) -> Result<String, String> {
        let mut message = result.message.clone();
        if !result.edits.is_empty() {
            let changed = self.apply_plugin_edits(&result.edits, grid)?;
            message = format!("{message} ({changed} byte(s) changed)");
        }
        {
            let mut st = self.inner.borrow_mut();
            for bm in &result.bookmarks {
                if !st.bookmarks.contains(bm) {
                    st.bookmarks.push(*bm);
                }
            }
            st.bookmarks.sort();
            st.bookmarks.dedup();
            for ann in &result.annotations {
                let comment = if !ann.comment.is_empty() { ann.comment.clone() } else { ann.label.clone() };
                if !comment.is_empty() {
                    st.plugin_annotations.insert(ann.offset, comment);
                }
            }
        }
        self.refresh_inspector();
        if self.inner.borrow().plugin_manager.has_enabled_annotation_plugin() {
            self.refresh_plugin_annotations(grid);
        }
        grid.queue_draw();
        Ok(message)
    }

    fn run_plugin_command(&self, plugin: PluginHandle, command_id: String, arg: Option<String>, grid: &HexGrid) {
        let (path, caret, file_len, selection, selection_bytes) = {
            let st = self.inner.borrow();
            let sel = selection_range(&st);
            let bytes = sel.and_then(|(a, b)| {
                let len = (b - a + 1) as usize;
                let doc = st.document.clone()?;
                let mut buf = vec![0u8; len];
                let d = doc.lock().ok()?;
                let n = d.read_at(a, &mut buf).ok()?;
                buf.truncate(n);
                Some(buf)
            });
            (st.path.clone(), st.caret, st.file_len, sel, bytes)
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<PluginInvocationResult, String>>();
        thread::spawn(move || {
            let r = plugin.invoke_command(PluginCommandContext {
                command: &command_id,
                file: path.as_deref(),
                offset: caret,
                file_len,
                selection,
                selection_bytes: selection_bytes.as_deref(),
                arg: arg.as_deref(),
            });
            let _ = tx.send(r);
        });
        let app = self.clone();
        let grid = grid.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(result)) => {
                    match app.apply_plugin_invocation_result(result, &grid) {
                        Ok(msg) => { let st = app.inner.borrow(); set_status(&st, &msg); }
                        Err(err) => { let st = app.inner.borrow(); set_status(&st, &format!("Plugin command failed: {err}")); }
                    }
                    glib::ControlFlow::Break
                }
                Ok(Err(err)) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Plugin command failed: {err}"));
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn run_plugin_transform(&self, plugin: PluginHandle, grid: &HexGrid) {
        let (path, selection, bytes) = {
            let st = self.inner.borrow();
            let sel = selection_range(&st).or_else(|| {
                if st.file_len > 0 { Some((st.caret, st.caret)) } else { None }
            });
            let Some((a, b)) = sel else {
                set_status(&st, "Open a file and select bytes to transform");
                return;
            };
            let len = (b - a + 1) as usize;
            let doc = match st.document.clone() {
                Some(d) => d,
                None => { set_status(&st, "Open a file first"); return; }
            };
            let mut buf = vec![0u8; len];
            let n = match doc.lock().ok().and_then(|d| d.read_at(a, &mut buf).ok()) {
                Some(n) => n,
                None => { set_status(&st, "Failed to read selection"); return; }
            };
            buf.truncate(n);
            (st.path.clone(), (a, b), buf)
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();
        let offset = selection.0;
        thread::spawn(move || {
            let r = plugin.transform_selection(path.as_deref(), offset, &bytes);
            let _ = tx.send(r);
        });
        let app = self.clone();
        let grid = grid.clone();
        let expected_len = (selection.1 - selection.0 + 1) as usize;
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(new_bytes)) => {
                    if new_bytes.len() != expected_len {
                        let st = app.inner.borrow();
                        set_status(&st, &format!("Transform failed: expected {} bytes, got {}", expected_len, new_bytes.len()));
                        return glib::ControlFlow::Break;
                    }
                    let edits = vec![plugin::PluginEdit { offset: selection.0, bytes: new_bytes }];
                    match app.apply_plugin_edits(&edits, &grid) {
                        Ok(changed) => { let st = app.inner.borrow(); set_status(&st, &format!("Transform applied ({} byte(s) changed)", changed)); }
                        Err(err) => { let st = app.inner.borrow(); set_status(&st, &format!("Transform failed: {err}")); }
                    }
                    glib::ControlFlow::Break
                }
                Ok(Err(err)) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Transform failed: {err}"));
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn run_plugin_analyze(&self, plugin: PluginHandle, grid: &HexGrid) {
        let (path, file_len, offset, length) = {
            let st = self.inner.borrow();
            let (offset, length) = if let Some((a, b)) = selection_range(&st) {
                (a, b - a + 1)
            } else {
                (0, st.file_len)
            };
            (st.path.clone(), st.file_len, offset, length)
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<plugin::PluginAnalyzeResult, String>>();
        thread::spawn(move || {
            let r = plugin.analyze(path.as_deref(), file_len, offset, length);
            let _ = tx.send(r);
        });
        let app = self.clone();
        let grid = grid.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(result)) => {
                    {
                        let mut st = app.inner.borrow_mut();
                        for bm in &result.bookmarks {
                            if !st.bookmarks.contains(bm) {
                                st.bookmarks.push(*bm);
                            }
                        }
                        st.bookmarks.sort();
                        st.bookmarks.dedup();
                        for ann in &result.annotations {
                            let comment = if !ann.comment.is_empty() { ann.comment.clone() } else { ann.label.clone() };
                            if !comment.is_empty() {
                                st.plugin_annotations.insert(ann.offset, comment);
                            }
                        }
                        set_status(&st, &result.message);
                    }
                    app.refresh_inspector();
                    app.refresh_plugin_annotations(&grid);
                    grid.queue_draw();
                    glib::ControlFlow::Break
                }
                Ok(Err(err)) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Analyze failed: {err}"));
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn apply_plugin_edits(&self, edits: &[plugin::PluginEdit], grid: &HexGrid) -> Result<usize, String> {
        let state = self.inner.borrow_mut();
        if !state.edit_mode {
            return Err("View mode: enable Edit Mode to apply plugin edits".into());
        }
        let document = state.document.clone().ok_or("Open a file first")?;
        let file_len = state.file_len;
        if file_len == 0 {
            return Err("Open a file first".into());
        }
        let mut total = 0usize;
        let mut doc = document.lock().map_err(|_| "Document lock poisoned".to_string())?;
        for edit in edits {
            if edit.bytes.is_empty() {
                continue;
            }
            let end = edit.offset.checked_add(edit.bytes.len() as u64).ok_or("Edit offset overflow")?;
            if end > file_len {
                return Err(format!(
                    "Plugin edit out of range: 0x{:X}..0x{:X} (file len 0x{:X})",
                    edit.offset,
                    end - 1,
                    file_len
                ));
            }
            for (i, &new_byte) in edit.bytes.iter().enumerate() {
                let offset = edit.offset + i as u64;
                let before = doc.read_byte(offset).map_err(|e| e.to_string())?;
                if before != new_byte {
                    doc.apply_edit(offset, before, new_byte).map_err(|e| e.to_string())?;
                    total += 1;
                }
            }
        }
        drop(doc);
        AppState::update_edit_actions(&state);
        set_status(&state, &format!("Applied plugin edits: {} byte(s) changed", total));
        drop(state);
        grid.queue_draw();
        self.refresh_inspector();
        self.refresh_plugin_annotations(grid);
        Ok(total)
    }

    fn paste_hex(&self, text: &str, grid: &HexGrid) -> Result<(), String> {
        let bytes = parse_hex_bytes(text)?;
        let plan = {
            let state = self.inner.borrow();
            if !state.edit_mode {
                return Err("View mode: enable Edit Mode to paste".into());
            }
            if state.document.is_none() {
                return Err("Open a file first".into());
            }
            plan_paste(
                state.file_len,
                selection_range(&state),
                state.caret,
                bytes.len(),
                state.settings.paste_overflow_warning,
                state.settings.paste_overflow_insert_after,
            )?
        };
        match plan {
            PastePlan::Apply(action) => self.apply_paste_action(&bytes, action, grid),
            PastePlan::AskOverflow {
                start,
                selection_len,
                clipboard_len,
            } => {
                let window = grid
                    .widget
                    .root()
                    .and_then(|root| root.downcast::<gtk::Window>().ok());
                let (epoch, file_len, insert_after_default) = {
                    let state = self.inner.borrow();
                    (
                        state.document_epoch,
                        state.file_len,
                        state.settings.paste_overflow_insert_after,
                    )
                };
                show_paste_overflow_dialog(
                    self.clone(),
                    grid.clone(),
                    window,
                    bytes,
                    PasteOverflowInfo {
                        start,
                        selection_len,
                        clipboard_len,
                        insert_after_default,
                        epoch,
                        file_len,
                    },
                );
                Ok(())
            }
        }
    }

    fn apply_paste_action(
        &self,
        bytes: &[u8],
        action: PasteAction,
        grid: &HexGrid,
    ) -> Result<(), String> {
        let PasteAction::Replace {
            offset,
            remove_len,
            insert_len,
        } = action;
        if insert_len == 0 || insert_len > bytes.len() {
            return Err("Internal paste error: invalid byte count".into());
        }
        let mut state = self.inner.borrow_mut();
        if !state.edit_mode {
            return Err("View mode: enable Edit Mode to paste".into());
        }
        let document = state.document.clone().ok_or("Open a file first")?;
        let structural = remove_len != insert_len as u64;
        if structural {
            Self::cancel_active_search(&mut state);
        }
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document
                .splice(offset, remove_len, &bytes[..insert_len])
                .map_err(|e| e.to_string())?
        };
        let unchanged = !outcome.changed;
        state.caret = offset
            .saturating_add(insert_len as u64)
            .saturating_sub(1)
            .min(outcome.new_len.saturating_sub(1));
        state.selection_anchor = None;
        state.nibble_high = true;
        Self::after_document_change(
            &mut state,
            outcome.old_len,
            outcome.new_len,
            Some((offset, remove_len, insert_len as u64)),
        );
        if unchanged {
            set_status(
                &state,
                &format!(
                    "Paste made no byte changes ({} byte(s), length {})",
                    insert_len, outcome.new_len
                ),
            );
            drop(state);
            grid.widget.queue_draw();
            self.refresh_inspector();
            self.refresh_result_label();
            return Ok(());
        }
        let len_note = if outcome.new_len > outcome.old_len {
            format!("; file grew by {} byte(s)", outcome.new_len - outcome.old_len)
        } else if outcome.new_len < outcome.old_len {
            format!("; file shrank by {} byte(s)", outcome.old_len - outcome.new_len)
        } else {
            String::new()
        };
        let verb = if remove_len == 0 { "Inserted" } else { "Pasted" };
        set_status(
            &state,
            &format!(
                "{verb} {insert_len} byte(s) at 0x{offset:X}{len_note} (length {})",
                outcome.new_len
            ),
        );
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
        self.refresh_result_label();
        self.refresh_plugin_annotations(grid);
        Ok(())
    }

    /// Instruction covering the caret, as `(offset, byte_len, rendered_text)`.
    fn current_disasm_instruction(&self) -> Result<(u64, u64, String), String> {
        let state = self.inner.borrow();
        if state.file_len == 0 || state.document.is_none() {
            return Err("Open a file first".into());
        }
        if !state.disasm_enabled {
            return Err("Show the disassembly pane to edit an instruction".into());
        }
        let line = state
            .disasm_lines
            .iter()
            .find(|l| state.caret >= l.offset && state.caret < l.offset + l.len as u64)
            .or_else(|| {
                disasm_line_index(&state.disasm_lines, state.caret)
                    .and_then(|idx| state.disasm_lines.get(idx))
            })
            .ok_or_else(|| "No decoded instruction at the caret".to_string())?;
        if line.asm.is_empty() {
            return Err("Instruction at the caret is undecodable".into());
        }
        Ok((line.offset, line.len as u64, line.asm.clone()))
    }

    /// Assemble `text` for the caret instruction without modifying the
    /// document yet. A shorter encoding may need NOP padding confirmation.
    fn prepare_instruction_edit(&self, text: &str) -> Result<PreparedInstructionEdit, String> {
        let (epoch, offset, remove_len, bitness, syntax) = {
            let state = self.inner.borrow();
            if !state.edit_mode {
                return Err("View mode: enable Edit Mode to edit instructions".into());
            }
            if state.file_len == 0 || state.document.is_none() {
                return Err("Open a file first".into());
            }
            let (offset, remove_len, _) = self.current_disasm_instruction()?;
            (
                state.document_epoch,
                offset,
                remove_len,
                state.disasm_effective_bitness,
                state.disasm_syntax,
            )
        };
        let bytes = hexdisasm::assemble(text, offset, bitness, syntax)
            .map_err(|e| format!("Assembly failed: {e}"))?;
        if bytes.is_empty() {
            return Err("Assembly produced no bytes".into());
        }
        Ok(PreparedInstructionEdit {
            offset,
            remove_len,
            bytes,
            epoch,
        })
    }

    /// Apply a prepared instruction edit via a size-changing, undoable splice.
    /// When the encoding is shorter than the old instruction, `pad_with_nops`
    /// fills the remaining slot bytes with `0x90` instead of shrinking.
    fn apply_instruction_edit(
        &self,
        grid: &HexGrid,
        plan: &PreparedInstructionEdit,
        pad_with_nops: bool,
    ) -> Result<usize, String> {
        let bytes = plan.final_bytes(pad_with_nops);
        let inserted_len = bytes.len() as u64;
        let offset = plan.offset;
        let remove_len = plan.remove_len;
        let mut state = self.inner.borrow_mut();
        if !state.edit_mode {
            return Err("View mode: enable Edit Mode to edit instructions".into());
        }
        if state.document_epoch != plan.epoch {
            return Err("Document changed while editing the instruction".into());
        }
        let document = state.document.clone().ok_or("Open a file first")?;
        if remove_len != inserted_len {
            Self::cancel_active_search(&mut state);
        }
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document
                .splice(offset, remove_len, &bytes)
                .map_err(|e| e.to_string())?
        };
        state.caret = offset.min(outcome.new_len.saturating_sub(1));
        state.selection_anchor = None;
        state.nibble_high = true;
        Self::after_document_change(
            &mut state,
            outcome.old_len,
            outcome.new_len,
            Some((offset, remove_len, inserted_len)),
        );
        let padding = plan.padding_len();
        let detail = if pad_with_nops && padding > 0 {
            format!(
                "padded {padding} byte(s) with NOP to fill the {remove_len}-byte slot, length {}",
                outcome.new_len
            )
        } else {
            format!(
                "{remove_len} -> {inserted_len} byte(s), length {}",
                outcome.new_len
            )
        };
        set_status(
            &state,
            &format!(
                "Assembled {} byte(s) at 0x{offset:X} ({detail})",
                plan.bytes.len()
            ),
        );
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
        self.refresh_result_label();
        self.refresh_plugin_annotations(grid);
        self.refresh_disassembly();
        Ok(bytes.len())
    }

    fn delete_selection_or_byte(&self, grid: &HexGrid) -> Result<(), String> {
        let mut state = self.inner.borrow_mut();
        if !state.edit_mode {
            return Err("View mode: enable Edit Mode to delete bytes".into());
        }
        let document = state.document.clone().ok_or("Open a file first")?;
        if state.file_len == 0 {
            set_status(&state, "File is empty; nothing to delete");
            return Ok(());
        }
        let (offset, count) = match selection_range(&state) {
            Some((a, b)) => (a, b - a + 1),
            None => (state.caret.min(state.file_len - 1), 1),
        };
        Self::cancel_active_search(&mut state);
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document
                .splice(offset, count, &[])
                .map_err(|e| e.to_string())?
        };
        if !outcome.changed {
            return Ok(());
        }
        state.caret = if outcome.new_len == 0 {
            0
        } else {
            offset.min(outcome.new_len - 1)
        };
        state.selection_anchor = None;
        state.nibble_high = true;
        Self::after_document_change(
            &mut state,
            outcome.old_len,
            outcome.new_len,
            Some((offset, count, 0)),
        );
        set_status(
            &state,
            &format!(
                "Deleted {count} byte(s) at 0x{offset:X} (length {})",
                outcome.new_len
            ),
        );
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
        self.refresh_result_label();
        self.refresh_plugin_annotations(grid);
        Ok(())
    }

    fn zero_selection_or_byte(&self, grid: &HexGrid) -> Result<(), String> {
        let mut state = self.inner.borrow_mut();
        if !state.edit_mode {
            return Err("View mode: enable Edit Mode to edit bytes".into());
        }
        let document = state.document.clone().ok_or("Open a file first")?;
        if state.file_len == 0 {
            set_status(&state, "File is empty; nothing to zero");
            return Ok(());
        }
        let (offset, count) = match selection_range(&state) {
            Some((a, b)) => (a, b - a + 1),
            None => (state.caret.min(state.file_len - 1), 1),
        };
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document
                .zero_fill(offset, count)
                .map_err(|e| e.to_string())?
        };
        if !outcome.changed {
            set_status(&state, "Byte(s) already 0x00");
            return Ok(());
        }
        state.caret = offset.min(outcome.new_len.saturating_sub(1));
        state.selection_anchor = None;
        state.nibble_high = true;
        Self::after_document_change(
            &mut state,
            outcome.old_len,
            outcome.new_len,
            Some((offset, count, count)),
        );
        set_status(
            &state,
            &format!("Zeroed {count} byte(s) at 0x{offset:X}"),
        );
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
        self.refresh_plugin_annotations(grid);
        Ok(())
    }
}

struct PasteOverflowInfo {
    start: u64,
    selection_len: u64,
    clipboard_len: usize,
    insert_after_default: bool,
    epoch: u64,
    file_len: u64,
}

fn show_paste_overflow_dialog(
    app: AppState,
    grid: HexGrid,
    window: Option<gtk::Window>,
    bytes: Vec<u8>,
    info: PasteOverflowInfo,
) {
    let PasteOverflowInfo {
        start,
        selection_len,
        clipboard_len,
        insert_after_default,
        epoch,
        file_len,
    } = info;
    let overflow = clipboard_len as u64 - selection_len;
    let secondary = format!(
        "Selected: {selection_len} byte(s)\nClipboard: {clipboard_len} byte(s)\nOverflow: {overflow} byte(s)\n\nOverwrite the selected bytes and insert the overflow after them, or overwrite only the selected bytes and stop?"
    );
    let dialog = gtk::MessageDialog::builder()
        .modal(true)
        .message_type(gtk::MessageType::Warning)
        .buttons(gtk::ButtonsType::None)
        .text("Clipboard is longer than the selection")
        .secondary_text(&secondary)
        .build();
    if let Some(window) = window {
        dialog.set_transient_for(Some(&window));
    }
    dialog.add_button(
        "Overwrite selection + insert overflow",
        ResponseType::Yes,
    );
    dialog.add_button("Overwrite selection only", ResponseType::No);
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.set_default_response(if insert_after_default {
        ResponseType::Yes
    } else {
        ResponseType::No
    });
    dialog.connect_response(move |dialog, response| {
        dialog.close();
        let insert_after = match response {
            ResponseType::Yes => true,
            ResponseType::No => false,
            _ => {
                let state = app.inner.borrow();
                set_status(&state, "Paste cancelled");
                return;
            }
        };
        let valid = {
            let state = app.inner.borrow();
            state.edit_mode
                && state.document_epoch == epoch
                && state.file_len == file_len
                && selection_range(&state)
                    == Some((start, start + selection_len - 1))
        };
        if !valid {
            let state = app.inner.borrow();
            set_status(&state, "Paste cancelled: document changed");
            return;
        }
        let action = resolve_overflow_action(
            start,
            selection_len,
            clipboard_len,
            insert_after,
        );
        if let Err(error) = app.apply_paste_action(&bytes, action, &grid) {
            let state = app.inner.borrow();
            set_status(&state, &format!("Paste failed: {error}"));
        }
    });
    dialog.present();
}

/// Width the inspector sidebar gets for a given paned allocation. The
/// sidebar keeps its preferred (default or user-dragged) width until that
/// would squeeze the hex pane below `GRID_PREFERRED_MIN_WIDTH`; past that
/// point the sidebar gives up space first, down to `SIDEBAR_MIN_WIDTH`.
fn desired_sidebar_width(allocation: i32, handle_width: i32, preferred: i32) -> i32 {
    let room_without_squeezing_grid =
        (allocation - handle_width - GRID_PREFERRED_MIN_WIDTH).max(SIDEBAR_MIN_WIDTH);
    preferred.clamp(SIDEBAR_MIN_WIDTH, room_without_squeezing_grid)
}

fn sidebar_position_for_width(allocation: i32, handle_width: i32, sidebar_width: i32) -> i32 {
    (allocation - handle_width - sidebar_width).max(0)
}

#[derive(Debug)]
struct SidebarPanedState {
    preferred_width: i32,
    last_width: i32,
    applying: bool,
}

impl SidebarPanedState {
    fn new() -> Self {
        Self {
            preferred_width: SIDEBAR_DEFAULT_WIDTH,
            last_width: 0,
            applying: false,
        }
    }
}

/// Move the divider so the sidebar gets its desired width for the current
/// allocation. The state borrow is dropped before `set_position`, whose
/// synchronous position notify would otherwise re-borrow it.
fn reconcile_sidebar_width(paned: &gtk::Paned, state: &Rc<RefCell<SidebarPanedState>>) {
    let allocation = paned.width();
    if allocation <= 0 {
        return;
    }
    let Some(end) = paned.end_child() else {
        return;
    };
    if !end.is_visible() {
        return;
    }
    let desired_position = {
        let state = state.borrow();
        sidebar_position_for_width(
            allocation,
            SIDEBAR_HANDLE_WIDTH,
            desired_sidebar_width(
                allocation,
                SIDEBAR_HANDLE_WIDTH,
                state.preferred_width,
            ),
        )
    };
    if paned.position() == desired_position {
        return;
    }
    state.borrow_mut().applying = true;
    paned.set_position(desired_position);
    state.borrow_mut().applying = false;
}

/// Record a changed paned allocation and report whether it changed.
/// Returns false when the change is already accounted for (the normal
/// second half of a position+max-position notify pair) or is our own
/// `set_position` from `reconcile_sidebar_width`.
fn sidebar_allocation_changed(
    paned: &gtk::Paned,
    state: &Rc<RefCell<SidebarPanedState>>,
) -> bool {
    let allocation = paned.width();
    if allocation <= 0 {
        return false;
    }
    let mut state = state.borrow_mut();
    if state.applying || allocation == state.last_width {
        return false;
    }
    state.last_width = allocation;
    true
}

/// Build the draggable hex-grid/sidebar paned. `resize-start` only makes a
/// growing window grow the hex pane while the sidebar keeps its width; the
/// width controller above supplies the shrinking half (sidebar first) that
/// the bare paned flags cannot express for both directions.
fn make_sidebar_paned(
    start: &Widget,
    end: &Widget,
    initial_position: i32,
) -> (gtk::Paned, Rc<RefCell<SidebarPanedState>>) {
    let paned = gtk::Paned::new(Orientation::Horizontal);
    paned.set_wide_handle(true);
    paned.set_resize_start_child(true);
    paned.set_resize_end_child(false);
    paned.set_shrink_start_child(false);
    paned.set_shrink_end_child(false);
    paned.set_start_child(Some(start));
    paned.set_end_child(Some(end));
    if initial_position > 0 {
        paned.set_position(initial_position);
    }
    let state = Rc::new(RefCell::new(SidebarPanedState::new()));

    // GTK4 widgets have no notify::width/height (allocation is not a
    // property), so allocation changes are observed through the paned's
    // own notifies, which fire inside its size allocation: `position`
    // changes on any resize that moves the divider, and `max-position`
    // (= allocation - sidebar minimum) changes on every other resize.
    // A position change at an unchanged allocation is a user drag.
    let position_state = state.clone();
    paned.connect_position_notify(move |paned| {
        if sidebar_allocation_changed(paned, &position_state) {
            reconcile_sidebar_width(paned, &position_state);
            return;
        }
        let mut state = position_state.borrow_mut();
        if state.applying || state.last_width <= 0 {
            return;
        }
        let Some(end) = paned.end_child() else {
            return;
        };
        if !end.is_visible() {
            return;
        }
        let sidebar = paned.width() - paned.position() - SIDEBAR_HANDLE_WIDTH;
        state.preferred_width =
            sidebar.clamp(SIDEBAR_MIN_WIDTH, paned.width().max(SIDEBAR_MIN_WIDTH));
    });

    let max_state = state.clone();
    paned.connect_max_position_notify(move |paned| {
        if sidebar_allocation_changed(paned, &max_state) {
            reconcile_sidebar_width(paned, &max_state);
        }
    });

    (paned, state)
}

/// Build the disassembly pane (header selectors + `DisasmWidget` with its own
/// scrollbar). The pane decodes the visible hex window on a worker thread; the
/// returned widget is the paned's end child and is hidden until the user
/// toggles it on.
fn build_disasm_pane(app_state: &AppState, grid: HexGrid) -> Widget {
    let boxw = GtkBox::new(Orientation::Vertical, 0);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    header.set_margin_start(10);
    header.set_margin_end(10);
    header.set_margin_top(4);
    header.set_margin_bottom(4);

    let title = Label::new(Some("Disassembly"));
    title.set_halign(Align::Start);
    title.add_css_class("heading");

    let bitness_combo = gtk::ComboBoxText::new();
    bitness_combo.append(Some("auto"), "Auto");
    bitness_combo.append(Some("16"), "16-bit");
    bitness_combo.append(Some("32"), "32-bit");
    bitness_combo.append(Some("64"), "64-bit");
    bitness_combo.set_active_id(Some("auto"));
    bitness_combo.set_tooltip_text(Some("Decode mode (Auto detects x86 ELF/PE)"));

    let syntax_combo = gtk::ComboBoxText::new();
    syntax_combo.append(Some("nasm"), "NASM");
    syntax_combo.append(Some("intel"), "Intel");
    syntax_combo.append(Some("gas"), "AT&T");
    syntax_combo.set_active_id(Some("nasm"));
    syntax_combo.set_tooltip_text(Some("Assembly syntax"));

    let edit_button = Button::with_label("Edit…");
    edit_button.set_tooltip_text(Some("Edit instruction at caret (Ctrl+Shift+E)"));
    app_state.inner.borrow_mut().disasm_edit_button = Some(edit_button.clone());

    let status_label = Label::new(None);
    status_label.set_halign(Align::Start);
    status_label.set_hexpand(true);
    status_label.add_css_class("dim-label");
    status_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);

    header.append(&title);
    header.append(&bitness_combo);
    header.append(&syntax_combo);
    header.append(&edit_button);
    header.append(&status_label);

    {
        let app = app_state.clone();
        let grid = grid.clone();
        edit_button.connect_clicked(move |button| {
            if let Some(root) = button.root() {
                if let Ok(window) = root.downcast::<ApplicationWindow>() {
                    show_edit_instruction_dialog(&window, app.clone(), grid.clone());
                }
            }
        });
    }

    let scrollbar = gtk::Scrollbar::new(Orientation::Vertical, None::<&gtk::Adjustment>);
    let adjustment = scrollbar.adjustment();

    let disasm_widget = disasm_imp::DisasmWidget::create(app_state.clone());
    disasm_widget.set_hexpand(true);
    disasm_widget.set_vexpand(true);

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Automatic)
        .vscrollbar_policy(PolicyType::Never)
        .propagate_natural_width(false)
        .propagate_natural_height(false)
        .min_content_width(200)
        .child(&disasm_widget)
        .hexpand(true)
        .vexpand(true)
        .build();

    let row = GtkBox::new(Orientation::Horizontal, 0);
    row.append(&scroll);
    row.append(&scrollbar);

    boxw.append(&header);
    boxw.append(&Separator::new(Orientation::Horizontal));
    boxw.append(&row);

    {
        let mut state = app_state.inner.borrow_mut();
        state.disasm_label = Some(status_label.clone());
        state.disasm_widget = Some(disasm_widget.clone());
        state.disasm_adjustment = Some(adjustment.clone());
    }

    // Disasm scrollbar: keep `disasm_top_line` in sync.
    {
        let inner = app_state.inner.clone();
        let widget = disasm_widget.clone();
        adjustment.connect_value_changed(move |adj| {
            if let Ok(mut st) = inner.try_borrow_mut() {
                st.disasm_top_line = adj.value().max(0.0) as u64;
                drop(st);
                widget.queue_draw();
            }
        });
    }

    // Mouse-wheel scroll within the disassembly pane.
    {
        let app = app_state.clone();
        let scroll_controller =
            gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll_controller.connect_scroll(move |_, _dx, dy| {
            if dy == 0.0 {
                return glib::Propagation::Proceed;
            }
            app.disasm_scroll_pages(dy);
            glib::Propagation::Stop
        });
        disasm_widget.add_controller(scroll_controller);
    }

    // Re-centre the caret instruction when the pane is (re)sized.
    {
        let app = app_state.clone();
        disasm_widget.connect_notify_local(Some("height"), move |_widget, _| {
            let caret = app.inner.borrow().caret;
            app.disasm_ensure_caret_visible(caret);
        });
    }

    // Bitness / syntax selectors.
    {
        let app = app_state.clone();
        bitness_combo.connect_changed(move |combo| {
            let bitness = match combo.active_id().as_deref() {
                Some("16") => Some(Bitness::Bits16),
                Some("32") => Some(Bitness::Bits32),
                Some("64") => Some(Bitness::Bits64),
                _ => None,
            };
            {
                let mut st = app.inner.borrow_mut();
                st.disasm_bitness_override = bitness;
                st.disasm_cache = None;
            }
            app.refresh_disassembly();
        });
    }
    {
        let app = app_state.clone();
        syntax_combo.connect_changed(move |combo| {
            let syntax = match combo.active_id().as_deref() {
                Some("intel") => Syntax::Intel,
                Some("gas") => Syntax::Gas,
                _ => Syntax::Nasm,
            };
            {
                let mut st = app.inner.borrow_mut();
                st.disasm_syntax = syntax;
                st.disasm_cache = None;
            }
            app.refresh_disassembly();
        });
    }

    boxw.upcast()
}

pub fn build_main_window_with_path(
    window: &ApplicationWindow,
    app_state: AppState,
    initial_file: Option<PathBuf>,
) -> Widget {
    // Install the persisted theme before the window is presented so the
    // first frame already uses it.
    app_state.apply_current_theme();
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.add_css_class("hexforge-root");

    let header = GtkBox::new(Orientation::Horizontal, 8);
    header.set_margin_start(10);
    header.set_margin_end(10);
    header.set_margin_top(8);
    header.set_margin_bottom(8);

    let open_button = Button::with_label("Open");
    let save_button = Button::with_label("Save");
    save_button.set_sensitive(false);
    let save_as_button = Button::with_label("Save As…");
    save_as_button.set_sensitive(false);
    save_as_button.set_tooltip_text(Some("Save a copy to another file (Ctrl+Shift+S)"));
    let undo_button = Button::with_label("Undo");
    undo_button.set_sensitive(false);
    let redo_button = Button::with_label("Redo");
    redo_button.set_sensitive(false);
    let edit_mode_check = gtk::CheckButton::with_label("Edit Mode");
    edit_mode_check.set_active(app_state.inner.borrow().edit_mode);
    edit_mode_check.set_tooltip_text(Some("Allow overwriting bytes in the current file"));
    let goto_entry = Entry::builder()
        .placeholder_text("Go to offset (hex, e.g. 1A2F)")
        .width_chars(24)
        .build();
    let search_mode_combo = gtk::ComboBoxText::new();
    search_mode_combo.append(Some("hex"), "HEX");
    search_mode_combo.append(Some("text"), "Text");
    search_mode_combo.set_active_id(Some("hex"));
    search_mode_combo.set_tooltip_text(Some("Search mode: hexadecimal bytes or plain text"));

    let search_entry = Entry::builder()
        .placeholder_text("Find hex bytes: 48 65 78")
        .hexpand(true)
        .build();
    let entry_for_mode = search_entry.clone();
    search_mode_combo.connect_changed(move |combo| {
        let text = match combo.active_id().as_deref() {
            Some("text") => "Find text string",
            _ => "Find hex bytes: 48 65 78",
        };
        entry_for_mode.set_placeholder_text(Some(text));
    });
    let find_button = Button::with_label("Next");
    let previous_button = Button::with_label("Prev");
    let count_button = Button::with_label("Count");
    let cancel_button = Button::with_label("Cancel");
    cancel_button.set_sensitive(false);
    let wrap_check = gtk::CheckButton::with_label("Wrap");
    let search_result_label = Label::new(Some("0/0"));
    search_result_label.set_tooltip_text(Some("Current search result / total (after Count)"));
    search_result_label.add_css_class("dim-label");
    let history_combo = gtk::ComboBoxText::with_entry();
    history_combo.set_hexpand(true);
    let title_label = Label::new(Some("No file open"));
    title_label.set_halign(Align::Start);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    title_label.set_width_chars(24);

    let sidebar_toggle = gtk::ToggleButton::with_label("Sidebar");
    sidebar_toggle.set_active(true);
    sidebar_toggle.set_tooltip_text(Some("Show/hide inspector sidebar"));

    let disasm_toggle = gtk::ToggleButton::with_label("Disasm");
    disasm_toggle.set_active(false);
    disasm_toggle.set_tooltip_text(Some("Show/hide the disassembly pane"));

    header.append(&open_button);
    header.append(&save_button);
    header.append(&save_as_button);
    header.append(&undo_button);
    header.append(&redo_button);
    header.append(&edit_mode_check);
    header.append(&title_label);
    header.append(&goto_entry);
    header.append(&sidebar_toggle);
    header.append(&disasm_toggle);

    let search_bar = GtkBox::new(Orientation::Horizontal, 8);
    search_bar.set_margin_start(10);
    search_bar.set_margin_end(10);
    search_bar.set_margin_top(0);
    search_bar.set_margin_bottom(8);
    search_bar.append(&history_combo);
    search_bar.append(&search_mode_combo);
    search_bar.append(&search_entry);
    search_bar.append(&previous_button);
    search_bar.append(&find_button);
    search_bar.append(&count_button);
    search_bar.append(&search_result_label);
    search_bar.append(&wrap_check);
    search_bar.append(&cancel_button);

    let scrollbar = gtk::Scrollbar::new(Orientation::Vertical, None::<&gtk::Adjustment>);
    let adjustment = scrollbar.adjustment();
    scrollbar.set_vexpand(true);

    let grid = HexGrid::new(app_state.clone());
    grid.widget.set_hexpand(true);
    grid.widget.set_vexpand(true);
    grid.widget.set_focusable(true);

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Automatic)
        .vscrollbar_policy(PolicyType::Never)
        .propagate_natural_width(false)
        .propagate_natural_height(false)
        .min_content_width(200)
        .child(&grid.widget)
        .hexpand(true)
        .vexpand(true)
        .build();

    let side_panel = GtkBox::new(Orientation::Vertical, 6);
    side_panel.set_margin_start(8);
    side_panel.set_margin_end(8);
    side_panel.set_margin_top(8);
    side_panel.set_margin_bottom(8);

    let inspector_title = Label::new(Some("Byte inspector"));
    inspector_title.set_halign(Align::Start);
    inspector_title.add_css_class("heading");
    let inspector_label = Label::new(Some("No file open"));
    inspector_label.set_halign(Align::Start);
    inspector_label.set_valign(Align::Start);
    inspector_label.set_selectable(true);
    inspector_label.set_xalign(0.0);
    inspector_label.set_wrap(true);
    inspector_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    let attrs = gtk::pango::AttrList::new();
    attrs.insert(gtk::pango::AttrFontDesc::new(
        &gtk::pango::FontDescription::from_string("Monospace 9"),
    ));
    inspector_label.set_attributes(Some(&attrs));

    let bookmarks_title = Label::new(Some("Bookmarks"));
    bookmarks_title.set_halign(Align::Start);
    bookmarks_title.add_css_class("heading");
    let initial_bookmark_hint = bookmark_shortcut_hint(&app_state.inner.borrow().settings);
    let bookmarks_label = Label::new(Some(&bookmarks_text(&[], 0, &initial_bookmark_hint)));
    bookmarks_label.set_halign(Align::Start);
    bookmarks_label.set_valign(Align::Start);
    bookmarks_label.set_selectable(true);
    bookmarks_label.set_xalign(0.0);
    bookmarks_label.set_wrap(true);
    bookmarks_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    let battrs = gtk::pango::AttrList::new();
    battrs.insert(gtk::pango::AttrFontDesc::new(
        &gtk::pango::FontDescription::from_string("Monospace 9"),
    ));
    bookmarks_label.set_attributes(Some(&battrs));

    side_panel.append(&inspector_title);
    side_panel.append(&inspector_label);
    side_panel.append(&Separator::new(Orientation::Horizontal));
    side_panel.append(&bookmarks_title);
    side_panel.append(&bookmarks_label);

    let side_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .child(&side_panel)
        .vexpand(true)
        .min_content_width(SIDEBAR_MIN_WIDTH)
        .build();

    let hex_pane = GtkBox::new(Orientation::Horizontal, 0);
    hex_pane.append(&scroll);
    hex_pane.append(&scrollbar);
    let (window_width, _) = app_state.window_size();
    let initial_position = sidebar_position_for_width(
        window_width,
        SIDEBAR_HANDLE_WIDTH,
        desired_sidebar_width(
            window_width,
            SIDEBAR_HANDLE_WIDTH,
            SIDEBAR_DEFAULT_WIDTH,
        ),
    );
    let (content, sidebar_state) = make_sidebar_paned(
        &hex_pane.clone().upcast::<Widget>(),
        &side_scroll.clone().upcast::<Widget>(),
        initial_position,
    );
    content.set_vexpand(true);

    {
        let side_scroll_toggle = side_scroll.clone();
        let paned_for_toggle = content.clone();
        let sidebar_state_toggle = sidebar_state.clone();
        sidebar_toggle.connect_toggled(move |btn| {
            let visible = btn.is_active();
            side_scroll_toggle.set_visible(visible);
            if visible {
                // The window may have shrunk while the sidebar was hidden;
                // re-apply the shrink-first width once allocation settles.
                let weak_paned = paned_for_toggle.downgrade();
                let state = sidebar_state_toggle.clone();
                glib::idle_add_local_once(move || {
                    if let Some(paned) = weak_paned.upgrade() {
                        reconcile_sidebar_width(&paned, &state);
                    }
                });
            }
        });
    }

    // Disassembly pane (hidden by default), shown below the hex grid.
    let disasm_box = build_disasm_pane(&app_state, grid.clone());
    disasm_box.set_visible(false);
    let outer = gtk::Paned::new(Orientation::Vertical);
    outer.set_wide_handle(true);
    outer.set_resize_start_child(true);
    outer.set_resize_end_child(false);
    outer.set_shrink_start_child(false);
    outer.set_shrink_end_child(true);
    outer.set_start_child(Some(&content));
    outer.set_end_child(Some(&disasm_box));
    outer.set_vexpand(true);

    {
        let app_for_disasm = app_state.clone();
        let box_for_disasm = disasm_box.clone();
        let paned_for_disasm = outer.clone();
        disasm_toggle.connect_toggled(move |btn| {
            let enabled = btn.is_active();
            box_for_disasm.set_visible(enabled);
            if enabled {
                let weak = paned_for_disasm.downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(paned) = weak.upgrade() {
                        let total = paned.height();
                        if total > 0 {
                            let min_end = 80.min(total / 3);
                            let pos = (total * 3 / 5)
                                .max(120)
                                .min(total.saturating_sub(min_end).max(1));
                            paned.set_position(pos);
                        }
                    }
                });
            }
            {
                let mut st = app_for_disasm.inner.borrow_mut();
                st.disasm_enabled = enabled;
                st.disasm_cache = None;
            }
            app_for_disasm.refresh_disassembly();
        });
    }

    let status = Label::new(Some("Ready — open a file to begin"));
    status.set_halign(Align::Start);
    status.set_margin_start(10);
    status.set_margin_end(10);
    status.set_margin_top(6);
    status.set_margin_bottom(6);
    status.add_css_class("dim-label");

    root.append(&header);
    root.append(&search_bar);
    root.append(&Separator::new(Orientation::Horizontal));
    root.append(&outer);
    root.append(&Separator::new(Orientation::Horizontal));
    root.append(&status);

    {
        let mut state = app_state.inner.borrow_mut();
        state.adjustment = Some(adjustment.clone());
        state.status = Some(status);
        state.title_label = Some(title_label);
        state.save_button = Some(save_button.clone());
        state.save_as_button = Some(save_as_button.clone());
        state.undo_button = Some(undo_button.clone());
        state.redo_button = Some(redo_button.clone());
        state.cancel_button = Some(cancel_button.clone());
        state.wrap_check = Some(wrap_check.clone());
        state.search_entry = Some(search_entry.clone());
        state.search_mode_combo = Some(search_mode_combo.clone());
        state.history_combo = Some(history_combo.clone());
        state.edit_mode_check = Some(edit_mode_check.clone());
        state.search_result_label = Some(search_result_label.clone());
        state.inspector_label = Some(inspector_label.clone());
        state.bookmarks_label = Some(bookmarks_label.clone());
        state.grid_widget = Some(grid.widget.clone());
    }

    let state_for_edit_mode = app_state.clone();
    let grid_for_edit_mode = grid.clone();
    edit_mode_check.connect_toggled(move |check| {
        let mut st = state_for_edit_mode.inner.borrow_mut();
        st.edit_mode = check.is_active();
        AppState::update_edit_actions(&st);
        set_status(
            &st,
            if st.edit_mode {
                "Edit mode enabled"
            } else {
                "View mode (locked)"
            },
        );
        drop(st);
        grid_for_edit_mode.widget.queue_draw();
    });

    connect_scroll_adjustment(&app_state, &adjustment, &grid);

    let scroll_controller =
        gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    let state_for_scroll = app_state.clone();
    let grid_for_scroll = grid.clone();
    scroll_controller.connect_scroll(move |_, _dx, dy| {
        if dy == 0.0 {
            return glib::Propagation::Proceed;
        }
        state_for_scroll.scroll_pages(dy, &grid_for_scroll);
        glib::Propagation::Stop
    });
    grid.widget.add_controller(scroll_controller);

    let state_for_resize = app_state.clone();
    let grid_for_resize = grid.clone();
    grid.widget.connect_notify_local(Some("height"), move |widget, _| {
        let height = widget.height();
        if height <= 0 {
            return;
        }
        let rows = visible_rows_from_height(height);
        let Ok(mut state) = state_for_resize.inner.try_borrow_mut() else {
            return;
        };
        if state.visible_rows == rows {
            return;
        }
        state.visible_rows = rows;
        configure_adjustment(&state);
        drop(state);
        grid_for_resize.widget.queue_draw();
    });

    let state_for_save = app_state.clone();
    let grid_for_save = grid.clone();
    save_button.connect_clicked(move |_| {
        if let Err(error) = state_for_save.save(&grid_for_save) {
            let state = state_for_save.inner.borrow();
            set_status(&state, &format!("Save failed: {error}"));
        }
    });

    let state_for_save_as = app_state.clone();
    let window_for_save_as = window.clone();
    let grid_for_save_as = grid.clone();
    save_as_button.connect_clicked(move |_| {
        show_save_as_chooser(
            &window_for_save_as,
            state_for_save_as.clone(),
            grid_for_save_as.clone(),
        );
    });

    let state_for_undo = app_state.clone();
    let grid_for_undo = grid.clone();
    undo_button.connect_clicked(move |_| {
        if let Err(error) = state_for_undo.undo(&grid_for_undo) {
            let state = state_for_undo.inner.borrow();
            set_status(&state, &format!("Undo failed: {error}"));
        }
    });

    let state_for_redo = app_state.clone();
    let grid_for_redo = grid.clone();
    redo_button.connect_clicked(move |_| {
        if let Err(error) = state_for_redo.redo(&grid_for_redo) {
            let state = state_for_redo.inner.borrow();
            set_status(&state, &format!("Redo failed: {error}"));
        }
    });

    let state_for_close = app_state.clone();
    let window_for_close = window.clone();
    let grid_for_close = grid.clone();
    window.connect_close_request(move |_| {
        let (w, h) = (window_for_close.width(), window_for_close.height());
        state_for_close.save_window_size(w, h);
        let dirty = state_for_close
            .inner
            .borrow()
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        if !dirty {
            return glib::Propagation::Proceed;
        }
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&window_for_close)
            .modal(true)
            .message_type(gtk::MessageType::Warning)
            .buttons(gtk::ButtonsType::None)
            .text("Unsaved changes")
            .secondary_text("Save your edits before closing?")
            .build();
        dialog.add_button("Save", gtk::ResponseType::Accept);
        dialog.add_button("Discard", gtk::ResponseType::Reject);
        dialog.add_button("Cancel", gtk::ResponseType::Cancel);
        let state = state_for_close.clone();
        let grid = grid_for_close.clone();
        let window_after_dialog = window_for_close.clone();
        dialog.connect_response(move |dialog, response| {
            match response {
                gtk::ResponseType::Accept => {
                    if state.save(&grid).is_ok() {
                        if let Some(app) = window_after_dialog.application() {
                            app.quit();
                        }
                    }
                }
                gtk::ResponseType::Reject => {
                    if let Some(app) = window_after_dialog.application() {
                        app.quit();
                    }
                }
                _ => {}
            }
            dialog.close();
        });
        dialog.present();
        glib::Propagation::Stop
    });

    let state_for_open = app_state.clone();
    let window_for_open = window.clone();
    let grid_for_open = grid.clone();
    open_button.connect_clicked(move |_| {
        let dirty = state_for_open
            .inner
            .borrow()
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        if dirty {
            let prompt = gtk::MessageDialog::builder()
                .transient_for(&window_for_open)
                .modal(true)
                .message_type(gtk::MessageType::Warning)
                .buttons(gtk::ButtonsType::None)
                .text("Unsaved changes")
                .secondary_text("Save changes before opening another file?")
                .build();
            prompt.add_button("Save", gtk::ResponseType::Accept);
            prompt.add_button("Discard", gtk::ResponseType::Reject);
            prompt.add_button("Cancel", gtk::ResponseType::Cancel);
            let state = state_for_open.clone();
            let grid = grid_for_open.clone();
            let window = window_for_open.clone();
            prompt.connect_response(move |dialog, response| {
                dialog.close();
                match response {
                    gtk::ResponseType::Accept => {
                        if state.save(&grid).is_ok() {
                            show_open_chooser(&window, state.clone(), grid.clone());
                        }
                    }
                    gtk::ResponseType::Reject => {
                        show_open_chooser(&window, state.clone(), grid.clone());
                    }
                    _ => {}
                }
            });
            prompt.present();
            return;
        }
        show_open_chooser(
            &window_for_open,
            state_for_open.clone(),
            grid_for_open.clone(),
        );
    });

    let grid_for_goto = grid.clone();
    let state_for_goto = app_state.clone();
    goto_entry.connect_activate(move |entry| {
        let raw = entry.text();
        let raw = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
        match u64::from_str_radix(raw, 16) {
            Ok(offset) if state_for_goto.len() > 0 => state_for_goto.goto(offset, &grid_for_goto),
            Ok(_) => {
                let state = state_for_goto.inner.borrow();
                set_status(&state, "Open a non-empty file first");
            }
            Err(_) => {
                let state = state_for_goto.inner.borrow();
                set_status(&state, "Invalid hex offset");
            }
        }
    });

    let grid_for_search = grid.clone();
    let state_for_search = app_state.clone();
    let entry_for_search = search_entry.clone();
    let wrap_for_search = wrap_check.clone();
    let run_query = move |direction: SearchDirection| {
        let entry = entry_for_search.clone();
        let grid = grid_for_search.clone();
        let state = state_for_search.clone();
        let wrap = wrap_for_search.is_active();
        let query = entry.text().to_string();
        let mode = search_mode_from_combo(&state.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if state.has_search_results_for(&query) {
                    state.goto_search_result(direction, &grid);
                } else {
                    {
                        let mut st = state.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    state.refresh_result_label();
                    state.search(pattern, &grid, direction, wrap, false);
                    state.remember_search(&query);
                }
            }
            Ok(_) => {
                let inner = state.inner.borrow();
                set_status(&inner, "Enter a search value");
            }
            Err(error) => {
                let inner = state.inner.borrow();
                set_status(&inner, &error);
            }
        }
    };
    let run_next = run_query.clone();
    find_button.connect_clicked(move |_| run_next(SearchDirection::Forward));
    let run_prev = run_query.clone();
    previous_button.connect_clicked(move |_| run_prev(SearchDirection::Backward));

    let grid_for_count = grid.clone();
    let state_for_count = app_state.clone();
    let entry_for_count = search_entry.clone();
    count_button.connect_clicked(move |_| {
        let query = entry_for_count.text().to_string();
        let mode = search_mode_from_combo(&state_for_count.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                state_for_count.count_matches(pattern, &query, &grid_for_count)
            }
            Ok(_) => {
                let state = state_for_count.inner.borrow();
                set_status(&state, "Enter a search value");
            }
            Err(error) => {
                let state = state_for_count.inner.borrow();
                set_status(&state, &error);
            }
        }
    });

    let state_for_cancel = app_state.clone();
    cancel_button.connect_clicked(move |_| state_for_cancel.cancel_search());

    let entry_for_history = search_entry.clone();
    history_combo.connect_changed(move |combo| {
        if let Some(text) = combo.active_text() {
            entry_for_history.set_text(&text);
        }
    });

    let grid_for_activate = grid.clone();
    let state_for_activate = app_state.clone();
    let wrap_for_activate = wrap_check.clone();
    search_entry.connect_activate(move |entry| {
        let query = entry.text().to_string();
        let wrap = wrap_for_activate.is_active();
        let mode = search_mode_from_combo(&state_for_activate.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if state_for_activate.has_search_results_for(&query) {
                    state_for_activate.goto_search_result(SearchDirection::Forward, &grid_for_activate);
                } else {
                    {
                        let mut st = state_for_activate.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    state_for_activate.refresh_result_label();
                    state_for_activate.search(
                        pattern,
                        &grid_for_activate,
                        SearchDirection::Forward,
                        wrap,
                        false,
                    );
                    state_for_activate.remember_search(&query);
                }
            }
            Ok(_) => {
                let state = state_for_activate.inner.borrow();
                set_status(&state, "Enter a search value");
            }
            Err(error) => {
                let state = state_for_activate.inner.borrow();
                set_status(&state, &error);
            }
        }
    });

    // --- Menu bar (feature 4) ---
    let menu_model = gio::Menu::new();

    let file_menu = gio::Menu::new();
    file_menu.append(Some("Open…"), Some("win.open"));
    let recents_menu = gio::Menu::new();
    file_menu.append_submenu(Some("Recents"), &recents_menu);
    file_menu.append(Some("Save"), Some("win.save"));
    file_menu.append(Some("Save As…"), Some("win.save-as"));
    file_menu.append(Some("Quit"), Some("win.quit"));
    menu_model.append_submenu(Some("File"), &file_menu);
    app_state.inner.borrow_mut().recents_menu = Some(recents_menu);
    app_state.rebuild_recents_menu();

    let edit_menu = gio::Menu::new();
    edit_menu.append(Some("Undo"), Some("win.undo"));
    edit_menu.append(Some("Redo"), Some("win.redo"));
    edit_menu.append(Some("Edit Instruction…"), Some("win.edit-instruction"));
    edit_menu.append(Some("Copy"), Some("hex.copy"));
    edit_menu.append(Some("Paste"), Some("hex.paste"));
    edit_menu.append(Some("Find"), Some("win.find"));
    edit_menu.append(Some("Find Next"), Some("win.find-next"));
    edit_menu.append(Some("Find Previous"), Some("win.find-prev"));
    menu_model.append_submenu(Some("Edit"), &edit_menu);

    let view_menu = gio::Menu::new();
    view_menu.append(Some("Go to Offset"), Some("win.goto"));
    view_menu.append(Some("Toggle Disassembly"), Some("win.toggle-disasm"));
    view_menu.append(Some("Toggle Bookmark"), Some("win.bookmark-toggle"));
    view_menu.append(Some("Next Bookmark"), Some("win.bookmark-next"));
    view_menu.append(Some("Previous Bookmark"), Some("win.bookmark-prev"));
    view_menu.append(Some("Clear Bookmarks"), Some("win.bookmark-clear"));
    menu_model.append_submenu(Some("View"), &view_menu);

    let tools_menu = gio::Menu::new();
    tools_menu.append(Some("Count Matches"), Some("win.count"));
    tools_menu.append(Some("Plugin Commands…"), Some("win.plugin-commands"));
    tools_menu.append(Some("Transform Selection (Plugin)…"), Some("win.plugin-transform"));
    tools_menu.append(Some("Analyze with Plugin…"), Some("win.plugin-analyze"));
    tools_menu.append(Some("Settings…"), Some("win.settings"));
    menu_model.append_submenu(Some("Tools"), &tools_menu);

    let help_menu = gio::Menu::new();
    help_menu.append(Some("About HexForge"), Some("win.about"));
    menu_model.append_submenu(Some("Help"), &help_menu);

    let menu_bar = gtk::PopoverMenuBar::from_model(Some(&menu_model));

    let act_open = gio::SimpleAction::new("open", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_open.connect_activate(move |_, _| {
        open_with_dirty_check(&w, s.clone(), g.clone(), None);
    });
    window.add_action(&act_open);

    // Parameterized by the recent file's path (see rebuild_recents_menu).
    let act_open_recent =
        gio::SimpleAction::new("open-recent", Some(glib::VariantTy::STRING));
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_open_recent.connect_activate(move |_, parameter| {
        let Some(path) = parameter.and_then(|p| p.get::<String>()) else {
            return;
        };
        open_with_dirty_check(&w, s.clone(), g.clone(), Some(PathBuf::from(path)));
    });
    window.add_action(&act_open_recent);

    let act_save = gio::SimpleAction::new("save", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_save.connect_activate(move |_, _| {
        if let Err(error) = s.save(&g) {
            let st = s.inner.borrow();
            set_status(&st, &format!("Save failed: {error}"));
        }
    });
    window.add_action(&act_save);

    let act_save_as = gio::SimpleAction::new("save-as", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_save_as.connect_activate(move |_, _| {
        show_save_as_chooser(&w, s.clone(), g.clone());
    });
    window.add_action(&act_save_as);

    let act_quit = gio::SimpleAction::new("quit", None);
    let w = window.clone();
    act_quit.connect_activate(move |_, _| { w.close(); });
    window.add_action(&act_quit);

    let act_undo = gio::SimpleAction::new("undo", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_undo.connect_activate(move |_, _| {
        if let Err(error) = s.undo(&g) {
            let st = s.inner.borrow();
            set_status(&st, &format!("Undo failed: {error}"));
        }
    });
    window.add_action(&act_undo);

    let act_redo = gio::SimpleAction::new("redo", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_redo.connect_activate(move |_, _| {
        if let Err(error) = s.redo(&g) {
            let st = s.inner.borrow();
            set_status(&st, &format!("Redo failed: {error}"));
        }
    });
    window.add_action(&act_redo);

    let act_find = gio::SimpleAction::new("find", None);
    let entry_focus = search_entry.clone();
    act_find.connect_activate(move |_, _| { entry_focus.grab_focus(); });
    window.add_action(&act_find);

    let act_goto = gio::SimpleAction::new("goto", None);
    let goto_focus = goto_entry.clone();
    act_goto.connect_activate(move |_, _| { goto_focus.grab_focus(); });
    window.add_action(&act_goto);

    let act_count = gio::SimpleAction::new("count", None);
    let s = app_state.clone();
    let g = grid.clone();
    let entry_c = search_entry.clone();
    act_count.connect_activate(move |_, _| {
        let query = entry_c.text().to_string();
        let mode = search_mode_from_combo(&s.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => s.count_matches(pattern, &query, &g),
            Ok(_) => { let st = s.inner.borrow(); set_status(&st, "Enter a search value"); }
            Err(error) => { let st = s.inner.borrow(); set_status(&st, &error); }
        }
    });
    window.add_action(&act_count);

    let act_find_next = gio::SimpleAction::new("find-next", None);
    let s = app_state.clone();
    let g = grid.clone();
    let e = search_entry.clone();
    act_find_next.connect_activate(move |_, _| {
        let query = e.text().to_string();
        let mode = search_mode_from_combo(&s.inner.borrow().search_mode_combo);
        let wrap = s.inner.borrow().wrap_check.as_ref().is_some_and(|c| c.is_active());
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if s.has_search_results_for(&query) {
                    s.goto_search_result(SearchDirection::Forward, &g);
                } else {
                    {
                        let mut st = s.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    s.refresh_result_label();
                    s.search(pattern, &g, SearchDirection::Forward, wrap, false);
                    s.remember_search(&query);
                }
            }
            Ok(_) => { let st = s.inner.borrow(); set_status(&st, "Enter a search value"); }
            Err(err) => { let st = s.inner.borrow(); set_status(&st, &err); }
        }
    });
    window.add_action(&act_find_next);

    let act_find_prev = gio::SimpleAction::new("find-prev", None);
    let s = app_state.clone();
    let g = grid.clone();
    let e = search_entry.clone();
    act_find_prev.connect_activate(move |_, _| {
        let query = e.text().to_string();
        let mode = search_mode_from_combo(&s.inner.borrow().search_mode_combo);
        let wrap = s.inner.borrow().wrap_check.as_ref().is_some_and(|c| c.is_active());
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if s.has_search_results_for(&query) {
                    s.goto_search_result(SearchDirection::Backward, &g);
                } else {
                    {
                        let mut st = s.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    s.refresh_result_label();
                    s.search(pattern, &g, SearchDirection::Backward, wrap, false);
                    s.remember_search(&query);
                }
            }
            Ok(_) => { let st = s.inner.borrow(); set_status(&st, "Enter a search value"); }
            Err(err) => { let st = s.inner.borrow(); set_status(&st, &err); }
        }
    });
    window.add_action(&act_find_prev);

    let act_bookmark_toggle = gio::SimpleAction::new("bookmark-toggle", None);
    let s = app_state.clone();
    act_bookmark_toggle.connect_activate(move |_, _| s.toggle_bookmark());
    window.add_action(&act_bookmark_toggle);

    let act_bookmark_next = gio::SimpleAction::new("bookmark-next", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_bookmark_next.connect_activate(move |_, _| s.goto_bookmark(SearchDirection::Forward, &g));
    window.add_action(&act_bookmark_next);

    let act_bookmark_prev = gio::SimpleAction::new("bookmark-prev", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_bookmark_prev.connect_activate(move |_, _| s.goto_bookmark(SearchDirection::Backward, &g));
    window.add_action(&act_bookmark_prev);

    let act_bookmark_clear = gio::SimpleAction::new("bookmark-clear", None);
    let s = app_state.clone();
    act_bookmark_clear.connect_activate(move |_, _| s.clear_bookmarks());
    window.add_action(&act_bookmark_clear);

    let act_about = gio::SimpleAction::new("about", None);
    let w = window.clone();
    act_about.connect_activate(move |_, _| {
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&w)
            .modal(true)
            .message_type(gtk::MessageType::Info)
            .buttons(gtk::ButtonsType::Close)
            .text("HexForge")
            .secondary_text("A fast Linux hex editor. Overwrite-only v1.")
            .build();
        dialog.connect_response(|d, _| d.close());
        dialog.present();
    });
    window.add_action(&act_about);

    let act_settings = gio::SimpleAction::new("settings", None);
    let w = window.clone();
    let s = app_state.clone();
    act_settings.connect_activate(move |_, _| {
        show_settings_dialog(&w, s.clone());
    });
    window.add_action(&act_settings);

    let act_toggle_disasm = gio::SimpleAction::new("toggle-disasm", None);
    let disasm_btn = disasm_toggle.clone();
    act_toggle_disasm.connect_activate(move |_, _| {
        disasm_btn.set_active(!disasm_btn.is_active());
    });
    window.add_action(&act_toggle_disasm);

    let act_edit_instruction = gio::SimpleAction::new("edit-instruction", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_edit_instruction.connect_activate(move |_, _| {
        show_edit_instruction_dialog(&w, s.clone(), g.clone());
    });
    window.add_action(&act_edit_instruction);

    let act_plugin_commands = gio::SimpleAction::new("plugin-commands", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_plugin_commands.connect_activate(move |_, _| {
        show_plugin_commands_dialog(&w, s.clone(), g.clone());
    });
    window.add_action(&act_plugin_commands);

    let act_plugin_transform = gio::SimpleAction::new("plugin-transform", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_plugin_transform.connect_activate(move |_, _| {
        show_plugin_transform_dialog(&w, s.clone(), g.clone());
    });
    window.add_action(&act_plugin_transform);

    let act_plugin_analyze = gio::SimpleAction::new("plugin-analyze", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_plugin_analyze.connect_activate(move |_, _| {
        show_plugin_analyze_dialog(&w, s.clone(), g.clone());
    });
    window.add_action(&act_plugin_analyze);

    // Copy/Paste actions on the grid widget so right-click menu and shortcuts resolve.
    let act_copy = gio::SimpleAction::new("copy", None);
    let s = app_state.clone();
    let gw = grid.widget.clone();
    act_copy.connect_activate(move |_, _| {
        match s.copy_selection_to_clipboard(&gw) {
            Ok(n) => { let st = s.inner.borrow(); set_status(&st, &format!("Copied {n} byte(s) as hex")); }
            Err(err) => { let st = s.inner.borrow(); set_status(&st, &format!("Copy failed: {err}")); }
        }
    });
    let action_group = gio::SimpleActionGroup::new();
    action_group.add_action(&act_copy);

    let act_paste = gio::SimpleAction::new("paste", None);
    let s = app_state.clone();
    let g = grid.clone();
    let gw2 = grid.widget.clone();
    act_paste.connect_activate(move |_, _| {
        let app_for_paste = s.clone();
        let grid = g.clone();
        let clipboard = gw2.clipboard();
        clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
            match result {
                Ok(Some(text)) => {
                    if let Err(err) = app_for_paste.paste_hex(text.as_str(), &grid) {
                        let st = app_for_paste.inner.borrow();
                        set_status(&st, &format!("Paste failed: {err}"));
                    }
                }
                Ok(None) => { let st = app_for_paste.inner.borrow(); set_status(&st, "Clipboard is empty"); }
                Err(err) => { let st = app_for_paste.inner.borrow(); set_status(&st, &format!("Paste failed: {err}")); }
            }
        });
    });
    action_group.add_action(&act_paste);
    grid.widget.insert_action_group("hex", Some(&action_group));

    root.prepend(&menu_bar);

    apply_shortcut_accels(window, &app_state);

    if let Some(path) = initial_file {
        if let Err(error) = app_state.open_path(path, &grid) {
            let state = app_state.inner.borrow();
            set_status(&state, &format!("Open failed: {error}"));
        }
    }
    app_state.refresh_inspector();

    grid.widget.grab_focus();
    root.upcast()
}

fn show_edit_instruction_dialog(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let (offset, len, asm) = match app_state.current_disasm_instruction() {
        Ok(info) => info,
        Err(err) => {
            let st = app_state.inner.borrow();
            set_status(&st, &err);
            return;
        }
    };
    let (bitness_label, syntax_label) = {
        let st = app_state.inner.borrow();
        let bitness = match st.disasm_effective_bitness {
            Bitness::Bits16 => "16-bit",
            Bitness::Bits32 => "32-bit",
            Bitness::Bits64 => "64-bit",
        };
        let syntax = match st.disasm_syntax {
            Syntax::Nasm => "NASM",
            Syntax::Intel => "Intel",
            Syntax::Gas => "AT&T",
        };
        (bitness, syntax)
    };
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Edit Instruction")
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Assemble", ResponseType::Ok);
    dialog.set_default_response(ResponseType::Ok);
    dialog.set_default_width(480);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let info = Label::new(Some(&format!(
        "0x{offset:X} · {len} byte(s) · x86-{bitness_label} · {syntax_label} syntax"
    )));
    info.set_halign(Align::Start);
    info.add_css_class("dim-label");
    content.append(&info);
    let entry = Entry::builder()
        .text(&asm)
        .activates_default(true)
        .hexpand(true)
        .build();
    content.append(&entry);
    let error_label = Label::new(None);
    error_label.set_halign(Align::Start);
    error_label.set_wrap(true);
    error_label.add_css_class("dim-label");
    content.append(&error_label);

    let app = app_state.clone();
    let grid_c = grid.clone();
    let entry_c = entry.clone();
    let error_c = error_label.clone();
    dialog.connect_response(move |d, response| {
        if response != ResponseType::Ok {
            d.close();
            return;
        }
        error_c.set_text("");
        let text = entry_c.text().to_string();
        let plan = match app.prepare_instruction_edit(&text) {
            Ok(plan) => Rc::new(plan),
            Err(err) => {
                error_c.set_text(&err);
                return;
            }
        };
        if plan.needs_nop_padding() {
            let padding = plan.padding_len();
            let warning = gtk::MessageDialog::builder()
                .transient_for(d)
                .modal(true)
                .title("Shorter instruction")
                .message_type(gtk::MessageType::Warning)
                .buttons(gtk::ButtonsType::None)
                .text("Assembled instruction is shorter than the original")
                .secondary_text(format!(
                    "The original instruction is {} byte(s), but the assembled encoding is {} byte(s). Fill the remaining {padding} byte(s) with NOP (0x90) to keep the instruction slot, or shrink the document?",
                    plan.remove_len,
                    plan.bytes.len()
                ))
                .build();
            warning.add_button("Fill with NOPs", ResponseType::Yes);
            warning.add_button("Shrink document", ResponseType::No);
            warning.add_button("Cancel", ResponseType::Cancel);
            warning.set_default_response(ResponseType::Yes);
            let app_w = app.clone();
            let grid_w = grid_c.clone();
            let error_w = error_c.clone();
            let edit_dialog = d.clone();
            let plan_w = plan.clone();
            warning.connect_response(move |w, response| {
                w.close();
                if response != ResponseType::Yes && response != ResponseType::No {
                    return;
                }
                let pad = response == ResponseType::Yes;
                match app_w.apply_instruction_edit(&grid_w, &plan_w, pad) {
                    Ok(_) => edit_dialog.close(),
                    Err(err) => error_w.set_text(&err),
                }
            });
            warning.present();
            return;
        }
        match app.apply_instruction_edit(&grid_c, &plan, false) {
            Ok(_) => d.close(),
            Err(err) => error_c.set_text(&err),
        }
    });
    dialog.present();
    entry.grab_focus();
}

fn show_plugin_commands_dialog(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let plugins = app_state.inner.borrow().plugin_manager.enabled_with_capability("commands");
    if plugins.is_empty() {
        let st = app_state.inner.borrow();
        set_status(&st, "No command-capable plugin enabled");
        return;
    }
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Plugin Commands")
        .build();
    dialog.add_button("Close", ResponseType::Close);
    dialog.add_button("Run", ResponseType::Ok);
    dialog.set_default_width(520);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let info = Label::new(Some("Select a plugin command. The command receives the current file, caret, and selection."));
    info.set_halign(Align::Start);
    info.set_wrap(true);
    content.append(&info);

    let combo = gtk::ComboBoxText::new();
    content.append(&combo);

    let arg_label = Label::new(Some("Argument (optional, passed as `arg`):"));
    arg_label.set_halign(Align::Start);
    content.append(&arg_label);
    let arg_entry = Entry::builder().placeholder_text("argument").build();
    content.append(&arg_entry);

    let status_label = Label::new(Some("Loading commands…"));
    status_label.set_halign(Align::Start);
    status_label.add_css_class("dim-label");
    content.append(&status_label);

    // Load commands async.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<(PluginHandle, plugin::PluginCommandInfo)>>();
    let plugins_for_thread = plugins.clone();
    thread::spawn(move || {
        let mut items = Vec::new();
        for p in plugins_for_thread {
            match p.list_commands() {
                Ok(cmds) => {
                    for c in cmds {
                        items.push((p.clone(), c));
                    }
                }
                Err(_) => {
                    // Fallback: expose a generic invoke entry.
                    items.push((p.clone(), plugin::PluginCommandInfo {
                        id: "default".to_string(),
                        name: format!("{} (default)", p.manifest.name),
                        description: "Invoke plugin default command".to_string(),
                    }));
                }
            }
        }
        let _ = tx.send(items);
    });

    let combo_clone = combo.clone();
    let status_clone = status_label.clone();
    let items_cell: Rc<RefCell<Vec<(PluginHandle, plugin::PluginCommandInfo)>>> = Rc::new(RefCell::new(Vec::new()));
    let items_for_poll = items_cell.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
        match rx.try_recv() {
            Ok(items) => {
                if items.is_empty() {
                    status_clone.set_text("No commands reported by enabled plugins.");
                } else {
                    for (p, cmd) in &items {
                        let label = format!("{} — {} ({})", p.manifest.name, cmd.name, cmd.id);
                        combo_clone.append_text(&label);
                    }
                    combo_clone.set_active(Some(0));
                    status_clone.set_text(&format!("{} command(s) available.", items.len()));
                }
                *items_for_poll.borrow_mut() = items;
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                status_clone.set_text("Failed to load plugin commands.");
                glib::ControlFlow::Break
            }
        }
    });

    let app = app_state.clone();
    let grid_clone = grid.clone();
    let items_for_run = items_cell.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            let idx = combo.active().map(|i| i as usize);
            let arg = {
                let t = arg_entry.text().to_string();
                if t.is_empty() { None } else { Some(t) }
            };
            if let Some(idx) = idx {
                let items = items_for_run.borrow();
                if let Some((plugin, cmd)) = items.get(idx) {
                    app.run_plugin_command(plugin.clone(), cmd.id.clone(), arg, &grid_clone);
                }
            }
        }
        d.close();
    });
    dialog.present();
}

fn show_plugin_transform_dialog(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let plugins = app_state.inner.borrow().plugin_manager.enabled_with_capability("transform");
    if plugins.is_empty() {
        let st = app_state.inner.borrow();
        set_status(&st, "No transform-capable plugin enabled");
        return;
    }
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Transform Selection (Plugin)")
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Run", ResponseType::Ok);
    dialog.set_default_width(460);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let info = Label::new(Some("Select a plugin to transform the current selection (or caret byte). The plugin returns replacement bytes of the same length."));
    info.set_halign(Align::Start);
    info.set_wrap(true);
    content.append(&info);
    let combo = gtk::ComboBoxText::new();
    for p in &plugins {
        combo.append_text(&format!("{} ({})", p.manifest.name, p.manifest.id));
    }
    combo.set_active(Some(0));
    content.append(&combo);

    let app = app_state.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            if let Some(idx) = combo.active().map(|i| i as usize) {
                if let Some(plugin) = plugins.get(idx) {
                    app.run_plugin_transform(plugin.clone(), &grid);
                }
            }
        }
        d.close();
    });
    dialog.present();
}

fn show_plugin_analyze_dialog(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let plugins = app_state.inner.borrow().plugin_manager.enabled_with_capability("analyze");
    if plugins.is_empty() {
        let st = app_state.inner.borrow();
        set_status(&st, "No analyzer-capable plugin enabled");
        return;
    }
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Analyze with Plugin")
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Run", ResponseType::Ok);
    dialog.set_default_width(460);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let info = Label::new(Some("Select a plugin to analyze the current selection (or the whole file). Results may add annotations/bookmarks."));
    info.set_halign(Align::Start);
    info.set_wrap(true);
    content.append(&info);
    let combo = gtk::ComboBoxText::new();
    for p in &plugins {
        combo.append_text(&format!("{} ({})", p.manifest.name, p.manifest.id));
    }
    combo.set_active(Some(0));
    content.append(&combo);

    let app = app_state.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            if let Some(idx) = combo.active().map(|i| i as usize) {
                if let Some(plugin) = plugins.get(idx) {
                    app.run_plugin_analyze(plugin.clone(), &grid);
                }
            }
        }
        d.close();
    });
    dialog.present();
}

fn prompt_set_comment(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let (caret, file_len, has_plugin, existing, path, plugins) = {
        let state = app_state.inner.borrow();
        (
            state.caret,
            state.file_len,
            state.plugin_manager.has_enabled_annotation_plugin(),
            state.plugin_annotations.get(&state.caret).cloned().unwrap_or_default(),
            state.path.clone(),
            state.plugin_manager.enabled_with_capability("annotations"),
        )
    };
    if file_len == 0 {
        let state = app_state.inner.borrow();
        set_status(&state, "Open a file before adding comments");
        return;
    }
    if !has_plugin || plugins.is_empty() {
        let state = app_state.inner.borrow();
        set_status(&state, "No annotation plugin enabled (enable Comments plugin in Settings → Plugins)");
        return;
    }

    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Set Comment")
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Save", ResponseType::Ok);
    dialog.set_default_response(ResponseType::Ok);
    dialog.set_default_width(420);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let label = Label::new(Some(&format!("Comment for offset 0x{caret:X} ({}):", caret)));
    label.set_halign(Align::Start);
    let entry = Entry::builder()
        .text(&existing)
        .placeholder_text("Comment text (empty to delete)")
        .activates_default(true)
        .build();
    content.append(&label);
    content.append(&entry);

    let app = app_state.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            let comment = entry.text().to_string();
            let (tx, rx) = std::sync::mpsc::channel::<Result<PluginInvocationResult, String>>();
            let plugins = plugins.clone();
            let path = path.clone();
            let comment_for_thread = comment.clone();
            thread::spawn(move || {
                let mut last = Err("no annotation plugin handled the request".to_string());
                for p in plugins {
                    last = p.set_annotation(path.as_deref(), caret, &comment_for_thread);
                    if last.is_ok() {
                        break;
                    }
                }
                let _ = tx.send(last);
            });
            let app2 = app.clone();
            let grid2 = grid.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
                match rx.try_recv() {
                    Ok(Ok(result)) => {
                        {
                            let mut st = app2.inner.borrow_mut();
                            if comment.is_empty() {
                                st.plugin_annotations.remove(&caret);
                            } else {
                                st.plugin_annotations.insert(caret, comment.clone());
                            }
                            set_status(&st, &if result.message.is_empty() {
                                if comment.is_empty() { format!("Comment removed at 0x{caret:X}") }
                                else { format!("Comment set at 0x{caret:X}") }
                            } else {
                                result.message.clone()
                            });
                        }
                        grid2.queue_draw();
                        app2.refresh_plugin_annotations(&grid2);
                        app2.refresh_inspector();
                        glib::ControlFlow::Break
                    }
                    Ok(Err(err)) => {
                        let st = app2.inner.borrow();
                        set_status(&st, &format!("Comment failed: {err}"));
                        glib::ControlFlow::Break
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                }
            });
        }
        d.close();
    });
    dialog.present();
}

fn theme_status_text(theme: &crate::theme::Theme) -> String {
    format!(
        "Active theme: {} ({}) — {}",
        theme.name,
        theme.id,
        theme.source_label()
    )
}

fn show_settings_dialog(window: &ApplicationWindow, app_state: AppState) {
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Settings")
        .build();
    dialog.add_button("Close", ResponseType::Close);
    dialog.set_default_width(620);
    dialog.set_default_height(460);

    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let notebook = gtk::Notebook::new();
    notebook.set_vexpand(true);

    // --- General tab ---
    let general_box = GtkBox::new(Orientation::Vertical, 8);
    general_box.set_margin_top(12);
    general_box.set_margin_bottom(12);
    general_box.set_margin_start(12);
    general_box.set_margin_end(12);

    let settings = app_state.inner.borrow().settings.clone();

    let general_heading = Label::new(Some("General"));
    general_heading.set_halign(Align::Start);
    general_heading.add_css_class("heading");
    general_box.append(&general_heading);

    let backup_check = gtk::CheckButton::with_label("Automatically copy a backup to .bak before saving");
    backup_check.set_active(settings.backup_on_save);
    let edit_default_check = gtk::CheckButton::with_label("Open with Edit Mode activated by default");
    edit_default_check.set_active(settings.edit_mode_by_default);
    let paste_warn_check =
        gtk::CheckButton::with_label("Warn when pasted bytes are longer than the selection");
    paste_warn_check.set_active(settings.paste_overflow_warning);
    paste_warn_check.set_tooltip_text(Some(
        "Ask whether to insert the overflowing bytes after the selection or overwrite only the selected bytes.",
    ));
    let paste_insert_check = gtk::CheckButton::with_label(
        "Paste overflow: insert after the selection (otherwise overwrite selection only)",
    );
    paste_insert_check.set_active(settings.paste_overflow_insert_after);
    paste_insert_check.set_tooltip_text(Some(
        "Used when the longer-paste warning is disabled, and as the default choice in the warning dialog.",
    ));
    general_box.append(&backup_check);
    general_box.append(&edit_default_check);
    general_box.append(&paste_warn_check);
    general_box.append(&paste_insert_check);

    let s_backup = app_state.clone();
    backup_check.connect_toggled(move |check| {
        let mut st = s_backup.inner.borrow_mut();
        st.settings.backup_on_save = check.is_active();
        let _ = st.settings.save();
    });
    let s_default = app_state.clone();
    edit_default_check.connect_toggled(move |check| {
        let mut st = s_default.inner.borrow_mut();
        st.settings.edit_mode_by_default = check.is_active();
        let _ = st.settings.save();
    });
    let s_paste_warn = app_state.clone();
    paste_warn_check.connect_toggled(move |check| {
        let mut st = s_paste_warn.inner.borrow_mut();
        st.settings.paste_overflow_warning = check.is_active();
        let _ = st.settings.save();
    });
    let s_paste_insert = app_state.clone();
    paste_insert_check.connect_toggled(move |check| {
        let mut st = s_paste_insert.inner.borrow_mut();
        st.settings.paste_overflow_insert_after = check.is_active();
        let _ = st.settings.save();
    });

    notebook.append_page(&general_box, Some(&Label::new(Some("General"))));

    // --- Appearance tab ---
    let appearance_box = GtkBox::new(Orientation::Vertical, 8);
    appearance_box.set_margin_top(12);
    appearance_box.set_margin_bottom(12);
    appearance_box.set_margin_start(12);
    appearance_box.set_margin_end(12);

    let appearance_heading = Label::new(Some("Appearance"));
    appearance_heading.set_halign(Align::Start);
    appearance_heading.add_css_class("heading");
    appearance_box.append(&appearance_heading);

    let appearance_help = Label::new(Some(
        "Themes are editable XML files, searched in $HEXFORGE_THEME_PATH, ~/.config/hexforge/themes/*.xml, ./themes/*.xml, then the built-in themes. Copy a file from the themes/ directory, edit its colors, and reload below to apply your changes.",
    ));
    appearance_help.set_halign(Align::Start);
    appearance_help.set_xalign(0.0);
    appearance_help.set_wrap(true);
    appearance_help.add_css_class("dim-label");
    appearance_box.append(&appearance_help);

    let theme_combo = gtk::ComboBoxText::new();
    appearance_box.append(&theme_combo);

    let theme_status = Label::new(None::<&str>);
    theme_status.set_halign(Align::Start);
    theme_status.set_xalign(0.0);
    theme_status.set_wrap(true);
    appearance_box.append(&theme_status);

    let theme_errors = Label::new(None::<&str>);
    theme_errors.set_halign(Align::Start);
    theme_errors.set_xalign(0.0);
    theme_errors.set_wrap(true);
    theme_errors.add_css_class("dim-label");
    appearance_box.append(&theme_errors);

    let themes_cell: Rc<RefCell<Vec<crate::theme::Theme>>> = Rc::new(RefCell::new(Vec::new()));
    let theme_suppress = Rc::new(std::cell::Cell::new(false));

    let repopulate_themes: Rc<dyn Fn()> = {
        let combo = theme_combo.clone();
        let status = theme_status.clone();
        let errors = theme_errors.clone();
        let cell = themes_cell.clone();
        let suppress = theme_suppress.clone();
        let app = app_state.clone();
        Rc::new(move || {
            suppress.set(true);
            let catalog = crate::theme::discover_themes();
            combo.remove_all();
            for theme in &catalog.themes {
                let variant = if theme.variant.is_dark() { "dark" } else { "light" };
                combo.append(
                    Some(&theme.id),
                    &format!("{} ({}) [{}]", theme.name, theme.id, variant),
                );
            }
            let current_id = app.inner.borrow().settings.theme.clone();
            if !combo.set_active_id(Some(&current_id)) {
                combo.set_active(Some(0));
            }
            let active = catalog.resolve(&current_id);
            *cell.borrow_mut() = catalog.themes.clone();
            if catalog.errors.is_empty() {
                errors.set_text("");
            } else {
                errors.set_text(&format!("Theme file errors:\n{}", catalog.errors.join("\n")));
            }
            status.set_text(&theme_status_text(&active));
            suppress.set(false);
        })
    };
    repopulate_themes();

    theme_combo.connect_changed({
        let cell = themes_cell.clone();
        let suppress = theme_suppress.clone();
        let status = theme_status.clone();
        let app = app_state.clone();
        move |combo| {
            if suppress.get() {
                return;
            }
            let Some(id) = combo.active_id() else {
                return;
            };
            let theme = cell.borrow().iter().find(|theme| theme.id == id).cloned();
            if let Some(theme) = theme {
                status.set_text(&theme_status_text(&theme));
                app.set_theme(theme);
            }
        }
    });

    let reload_themes_button = Button::with_label("Reload themes");
    reload_themes_button.set_halign(Align::Start);
    let repopulate_for_reload = repopulate_themes.clone();
    reload_themes_button.connect_clicked(move |_| repopulate_for_reload());
    appearance_box.append(&reload_themes_button);

    notebook.append_page(&appearance_box, Some(&Label::new(Some("Appearance"))));

    // --- Plugins tab ---
    let plugins_box = GtkBox::new(Orientation::Vertical, 8);
    plugins_box.set_margin_top(12);
    plugins_box.set_margin_bottom(12);
    plugins_box.set_margin_start(12);
    plugins_box.set_margin_end(12);

    let plugins_heading = Label::new(Some("Plugins"));
    plugins_heading.set_halign(Align::Start);
    plugins_heading.add_css_class("heading");
    plugins_box.append(&plugins_heading);

    let plugins_help = Label::new(Some(
        "Plugins are discovered from $XDG_DATA_HOME/hexforge/plugins/<name>/plugin.toml (or ~/.local/share/hexforge/plugins),\n\
         ./plugins/<name>/plugin.toml, and HEXFORGE_PLUGIN_PATH. Each plugin is an external command that speaks JSON over stdin/stdout.",
    ));
    plugins_help.set_halign(Align::Start);
    plugins_help.set_xalign(0.0);
    plugins_help.set_wrap(true);
    plugins_help.add_css_class("dim-label");
    plugins_box.append(&plugins_help);

    let plugins_list = gtk::ListBox::new();
    plugins_list.set_selection_mode(gtk::SelectionMode::None);
    plugins_list.set_vexpand(true);

    let plugins_state = app_state.clone();
    let plugins_list_clone = plugins_list.clone();
    let rebuild_plugins = move || {
        while let Some(child) = plugins_list_clone.first_child() {
            plugins_list_clone.remove(&child);
        }
        let (plugins, disabled) = {
            let st = plugins_state.inner.borrow();
            (st.plugin_manager.plugins.clone(), st.settings.disabled_plugins.clone())
        };
        if plugins.is_empty() {
            let empty = Label::new(Some(
                "No plugins discovered.\n\nInstall a plugin directory containing plugin.toml, or place one under ./plugins/.",
            ));
            empty.set_halign(Align::Start);
            empty.set_xalign(0.0);
            empty.set_margin_top(8);
            empty.set_margin_bottom(8);
            empty.set_margin_start(8);
            empty.set_margin_end(8);
            plugins_list_clone.append(&empty);
        } else {
            for p in plugins {
                let row = GtkBox::new(Orientation::Horizontal, 10);
                row.set_margin_top(6);
                row.set_margin_bottom(6);
                row.set_margin_start(6);
                row.set_margin_end(6);

                let enabled = !disabled.iter().any(|d| d == &p.manifest.id);
                let check = gtk::CheckButton::new();
                check.set_active(enabled);
                check.set_valign(Align::Start);

                let text_box = GtkBox::new(Orientation::Vertical, 2);
                let title = Label::new(Some(&format!("{} ({}) v{}", p.manifest.name, p.manifest.id, p.manifest.version)));
                title.set_halign(Align::Start);
                title.set_xalign(0.0);
                title.add_css_class("heading");
                let caps = if p.manifest.capabilities.is_empty() { "(no capabilities)".to_string() } else { p.manifest.capabilities.join(", ") };
                let desc = format!(
                    "{}\nCapabilities: {}\nPath: {}",
                    if p.manifest.description.is_empty() { "(no description)" } else { &p.manifest.description },
                    caps,
                    p.manifest.manifest_path.display()
                );
                let detail = Label::new(Some(&desc));
                detail.set_halign(Align::Start);
                detail.set_xalign(0.0);
                detail.set_wrap(true);
                detail.add_css_class("dim-label");
                text_box.append(&title);
                text_box.append(&detail);
                text_box.set_hexpand(true);

                let s_toggle = plugins_state.clone();
                let pid = p.manifest.id.clone();
                check.connect_toggled(move |check| {
                    let enabled = check.is_active();
                    let mut st = s_toggle.inner.borrow_mut();
                    st.plugin_manager.set_enabled(&pid, enabled);
                    st.settings.disabled_plugins.retain(|d| d != &pid);
                    if !enabled {
                        st.settings.disabled_plugins.push(pid.clone());
                        st.settings.disabled_plugins.sort();
                        st.settings.disabled_plugins.dedup();
                    }
                    let _ = st.settings.save();
                    // Clear cached plugin-derived view data; it will refresh on next use.
                    st.plugin_annotations.clear();
                    st.plugin_inspector_fields.clear();
                });

                row.append(&check);
                row.append(&text_box);
                plugins_list_clone.append(&row);
            }
        }
    };
    rebuild_plugins();

    let plugins_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .min_content_height(260)
        .child(&plugins_list)
        .vexpand(true)
        .build();
    plugins_box.append(&plugins_scroll);

    let reload_button = Button::with_label("Reload plugins");
    reload_button.set_halign(Align::Start);
    let s_reload = app_state.clone();
    let rebuild_for_reload = {
        let plugins_state = app_state.clone();
        let plugins_list_clone = plugins_list.clone();
        move || {
            while let Some(child) = plugins_list_clone.first_child() {
                plugins_list_clone.remove(&child);
            }
            let (plugins, disabled) = {
                let st = plugins_state.inner.borrow();
                (st.plugin_manager.plugins.clone(), st.settings.disabled_plugins.clone())
            };
            if plugins.is_empty() {
                let empty = Label::new(Some("No plugins discovered.\n\nInstall a plugin directory containing plugin.toml, or place one under ./plugins/."));
                empty.set_halign(Align::Start);
                empty.set_xalign(0.0);
                empty.set_margin_top(8);
                empty.set_margin_bottom(8);
                empty.set_margin_start(8);
                empty.set_margin_end(8);
                plugins_list_clone.append(&empty);
            } else {
                for p in plugins {
                    let row = GtkBox::new(Orientation::Horizontal, 10);
                    row.set_margin_top(6);
                    row.set_margin_bottom(6);
                    row.set_margin_start(6);
                    row.set_margin_end(6);
                    let enabled = !disabled.iter().any(|d| d == &p.manifest.id);
                    let check = gtk::CheckButton::new();
                    check.set_active(enabled);
                    check.set_valign(Align::Start);
                    let text_box = GtkBox::new(Orientation::Vertical, 2);
                    let title = Label::new(Some(&format!("{} ({}) v{}", p.manifest.name, p.manifest.id, p.manifest.version)));
                    title.set_halign(Align::Start);
                    title.set_xalign(0.0);
                    title.add_css_class("heading");
                    let caps = if p.manifest.capabilities.is_empty() { "(no capabilities)".to_string() } else { p.manifest.capabilities.join(", ") };
                    let desc = format!(
                        "{}\nCapabilities: {}\nPath: {}",
                        if p.manifest.description.is_empty() { "(no description)" } else { &p.manifest.description },
                        caps,
                        p.manifest.manifest_path.display()
                    );
                    let detail = Label::new(Some(&desc));
                    detail.set_halign(Align::Start);
                    detail.set_xalign(0.0);
                    detail.set_wrap(true);
                    detail.add_css_class("dim-label");
                    text_box.append(&title);
                    text_box.append(&detail);
                    text_box.set_hexpand(true);
                    let s_toggle = plugins_state.clone();
                    let pid = p.manifest.id.clone();
                    check.connect_toggled(move |check| {
                        let enabled = check.is_active();
                        let mut st = s_toggle.inner.borrow_mut();
                        st.plugin_manager.set_enabled(&pid, enabled);
                        st.settings.disabled_plugins.retain(|d| d != &pid);
                        if !enabled {
                            st.settings.disabled_plugins.push(pid.clone());
                            st.settings.disabled_plugins.sort();
                            st.settings.disabled_plugins.dedup();
                        }
                        let _ = st.settings.save();
                        st.plugin_annotations.clear();
                        st.plugin_inspector_fields.clear();
                    });
                    row.append(&check);
                    row.append(&text_box);
                    plugins_list_clone.append(&row);
                }
            }
        }
    };
    reload_button.connect_clicked(move |_| {
        {
            let mut st = s_reload.inner.borrow_mut();
            let plugin_settings = PluginSettings {
                disabled: st.settings.disabled_plugins.clone(),
            };
            st.plugin_manager = PluginManager::discover(&plugin_settings);
            st.plugin_annotations.clear();
            st.plugin_inspector_fields.clear();
        }
        rebuild_for_reload();
    });
    plugins_box.append(&reload_button);

    notebook.append_page(&plugins_box, Some(&Label::new(Some("Plugins"))));

    // --- Keybindings tab ---
    let keys_box = GtkBox::new(Orientation::Vertical, 8);
    keys_box.set_margin_top(12);
    keys_box.set_margin_bottom(12);
    keys_box.set_margin_start(12);
    keys_box.set_margin_end(12);
    let keys_heading = Label::new(Some("Keybindings"));
    keys_heading.set_halign(Align::Start);
    keys_heading.add_css_class("heading");
    keys_box.append(&keys_heading);

    let keys_help = Label::new(Some(
        "Click Change… on a shortcut and press the new key or key combination (for example Ctrl+X). Changes apply immediately and persist in settings.conf; conflicting shortcuts are rejected. Press Esc while recording to cancel.",
    ));
    keys_help.set_halign(Align::Start);
    keys_help.set_xalign(0.0);
    keys_help.set_wrap(true);
    keys_help.add_css_class("dim-label");
    keys_box.append(&keys_help);

    let keys_list = gtk::ListBox::new();
    keys_list.set_selection_mode(gtk::SelectionMode::None);
    let key_rows: Rc<RefCell<Vec<(ShortcutAction, Label, Button)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let refresh_keybindings: Rc<dyn Fn()> = {
        let rows = key_rows.clone();
        let app = app_state.clone();
        Rc::new(move || {
            let settings = app.inner.borrow().settings.clone();
            for (action, key_label, reset_button) in rows.borrow().iter() {
                key_label.set_text(&settings.shortcut_label(*action));
                reset_button.set_sensitive(settings.keybindings.contains_key(action.id()));
            }
        })
    };
    for def in SHORTCUT_DEFS {
        let action = def.action;
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.set_margin_top(4);
        row.set_margin_bottom(4);
        row.set_margin_start(6);
        row.set_margin_end(6);
        let key_label = Label::new(Some(&settings.shortcut_label(action)));
        key_label.set_halign(Align::Start);
        key_label.set_width_chars(22);
        key_label.set_xalign(0.0);
        key_label.add_css_class("monospace");
        let action_label = Label::new(Some(def.label));
        action_label.set_halign(Align::Start);
        action_label.set_hexpand(true);
        action_label.set_xalign(0.0);
        action_label.set_wrap(true);
        let change_button = Button::with_label("Change…");
        change_button.set_valign(Align::Center);
        let reset_button = Button::with_label("Reset");
        reset_button.set_valign(Align::Center);
        reset_button.set_sensitive(settings.keybindings.contains_key(action.id()));
        {
            let w = window.clone();
            let s = app_state.clone();
            let refresh = refresh_keybindings.clone();
            change_button.connect_clicked(move |_| {
                show_shortcut_capture_dialog(&w, s.clone(), action, refresh.clone());
            });
        }
        {
            let w = window.clone();
            let s = app_state.clone();
            let refresh = refresh_keybindings.clone();
            reset_button.connect_clicked(move |_| {
                s.reset_shortcut_binding(action);
                apply_shortcut_accels(&w, &s);
                refresh();
            });
        }
        row.append(&key_label);
        row.append(&action_label);
        row.append(&change_button);
        row.append(&reset_button);
        key_rows
            .borrow_mut()
            .push((action, key_label, reset_button));
        keys_list.append(&row);
    }
    let keys_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .min_content_height(260)
        .child(&keys_list)
        .vexpand(true)
        .build();
    keys_box.append(&keys_scroll);

    let reset_all_button = Button::with_label("Reset all to defaults");
    reset_all_button.set_halign(Align::Start);
    {
        let w = window.clone();
        let s = app_state.clone();
        let refresh = refresh_keybindings.clone();
        reset_all_button.connect_clicked(move |_| {
            s.reset_all_shortcut_bindings();
            apply_shortcut_accels(&w, &s);
            refresh();
        });
    }
    keys_box.append(&reset_all_button);

    let fixed_label = Label::new(Some(
        "Fixed keys: arrows / PageUp / PageDown / Home / End move the caret (Shift extends selection or click-drag); in Edit Mode hex digits overwrite nibbles in the hex pane and printable ASCII overwrites bytes in the ASCII pane. Count is available from its button/menu.",
    ));
    fixed_label.set_halign(Align::Start);
    fixed_label.set_xalign(0.0);
    fixed_label.set_wrap(true);
    fixed_label.add_css_class("dim-label");
    keys_box.append(&fixed_label);
    notebook.append_page(&keys_box, Some(&Label::new(Some("Keybindings"))));

    content.append(&notebook);

    dialog.connect_response(|d, _| d.close());
    dialog.present();
}

fn show_shortcut_capture_dialog(
    parent: &ApplicationWindow,
    app_state: AppState,
    action: ShortcutAction,
    on_changed: Rc<dyn Fn()>,
) {
    let dialog = gtk::Dialog::builder()
        .transient_for(parent)
        .modal(true)
        .title(format!("Set Shortcut — {}", action.label()))
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.set_default_width(440);

    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let heading = Label::new(Some(&format!(
        "Press the new shortcut for “{}”",
        action.label()
    )));
    heading.set_halign(Align::Start);
    heading.set_xalign(0.0);
    heading.set_wrap(true);
    heading.add_css_class("heading");
    content.append(&heading);

    let current = app_state.inner.borrow().settings.shortcut_label(action);
    let current_label = Label::new(Some(&format!("Current shortcut: {current}")));
    current_label.set_halign(Align::Start);
    current_label.set_xalign(0.0);
    current_label.add_css_class("monospace");
    content.append(&current_label);

    let status = Label::new(Some(
        "Waiting for a key or key combination (for example Ctrl+X). Esc cancels.",
    ));
    status.set_halign(Align::Start);
    status.set_xalign(0.0);
    status.set_wrap(true);
    status.add_css_class("dim-label");
    content.append(&status);

    // While recording, window accelerators must not run the old action (for
    // example pressing Ctrl+Q to rebind another command must not quit).
    if let Some(app) = parent.application() {
        clear_shortcut_accels_for_app(&app);
    }
    {
        let parent = parent.clone();
        let app_state = app_state.clone();
        dialog.connect_response(move |d, _| {
            restore_shortcut_accels(&parent, &app_state);
            d.close();
        });
    }
    {
        let parent = parent.clone();
        let app_state = app_state.clone();
        dialog.connect_close_request(move |_| {
            restore_shortcut_accels(&parent, &app_state);
            glib::Propagation::Proceed
        });
    }

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let parent = parent.clone();
        let app_state = app_state.clone();
        let status = status.clone();
        let on_changed = on_changed.clone();
        let dialog_weak = dialog.downgrade();
        keys.connect_key_pressed(move |_, key, _, mods| {
            let ctrl = mods.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let alt = mods.contains(gtk::gdk::ModifierType::ALT_MASK);
            let shift = mods.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            let super_key = mods.contains(gtk::gdk::ModifierType::SUPER_MASK)
                || mods.contains(gtk::gdk::ModifierType::META_MASK);
            if key == Key::Escape && !ctrl && !alt && !shift && !super_key {
                if let Some(dialog) = dialog_weak.upgrade() {
                    dialog.response(ResponseType::Cancel);
                }
                return glib::Propagation::Stop;
            }
            if is_modifier_key(key) || key == Key::VoidSymbol {
                return glib::Propagation::Stop;
            }
            let shortcut = Shortcut::from_event(key, mods);
            match app_state.set_shortcut_binding(action, Some(shortcut)) {
                Ok(()) => {
                    apply_shortcut_accels(&parent, &app_state);
                    on_changed();
                    if let Some(dialog) = dialog_weak.upgrade() {
                        dialog.response(ResponseType::Ok);
                    }
                }
                Err(error) => {
                    status.set_text(&error);
                    status.remove_css_class("dim-label");
                }
            }
            glib::Propagation::Stop
        });
    }
    dialog.add_controller(keys);
    dialog.set_focusable(true);
    dialog.present();
    dialog.grab_focus();
}

/// Open `destination` (`None` = the file chooser), first prompting about
/// unsaved changes exactly like File -> Open always has.
fn open_with_dirty_check(
    window: &ApplicationWindow,
    state: AppState,
    grid: HexGrid,
    destination: Option<PathBuf>,
) {
    let dirty = state
        .inner
        .borrow()
        .document
        .as_ref()
        .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
    if !dirty {
        open_destination(window, &state, &grid, destination);
        return;
    }
    let prompt = gtk::MessageDialog::builder()
        .transient_for(window)
        .modal(true)
        .message_type(gtk::MessageType::Warning)
        .buttons(gtk::ButtonsType::None)
        .text("Unsaved changes")
        .secondary_text("Save changes before opening another file?")
        .build();
    prompt.add_button("Save", gtk::ResponseType::Accept);
    prompt.add_button("Discard", gtk::ResponseType::Reject);
    prompt.add_button("Cancel", gtk::ResponseType::Cancel);
    let ww = window.clone();
    prompt.connect_response(move |dialog, response| {
        dialog.close();
        match response {
            gtk::ResponseType::Accept => {
                if state.save(&grid).is_ok() {
                    open_destination(&ww, &state, &grid, destination.clone());
                }
            }
            gtk::ResponseType::Reject => {
                open_destination(&ww, &state, &grid, destination.clone());
            }
            _ => {}
        }
    });
    prompt.present();
}

fn open_destination(
    window: &ApplicationWindow,
    state: &AppState,
    grid: &HexGrid,
    destination: Option<PathBuf>,
) {
    match destination {
        Some(path) => {
            if let Err(error) = state.open_path(path.clone(), grid) {
                // A recent entry whose file vanished since the menu was
                // built is pruned instead of failing on every click.
                if !path.is_file() {
                    let mut st = state.inner.borrow_mut();
                    st.settings.forget_recent(&path);
                    let _ = st.settings.save();
                    drop(st);
                    state.rebuild_recents_menu();
                }
                let st = state.inner.borrow();
                set_status(&st, &format!("Open failed: {error}"));
            }
        }
        None => show_open_chooser(window, state.clone(), grid.clone()),
    }
}

fn show_open_chooser(window: &ApplicationWindow, state: AppState, grid: HexGrid) {
    let chooser = FileChooserNative::new(
        Some("Open binary file"),
        Some(window),
        FileChooserAction::Open,
        Some("Open"),
        Some("Cancel"),
    );
    chooser.connect_response(move |chooser, response| {
        if response == ResponseType::Accept {
            if let Some(path) = chooser.file().and_then(|file| file.path()) {
                if let Err(error) = state.open_path(path, &grid) {
                    let inner = state.inner.borrow();
                    set_status(&inner, &format!("Open failed: {error}"));
                }
            }
        }
        chooser.destroy();
    });
    chooser.show();
}

fn show_save_as_chooser(window: &ApplicationWindow, state: AppState, grid: HexGrid) {
    let current = {
        let inner = state.inner.borrow();
        if inner.document.is_none() {
            set_status(&inner, "Open a file before Save As");
            return;
        }
        inner.path.clone()
    };
    let chooser = FileChooserNative::new(
        Some("Save As"),
        Some(window),
        FileChooserAction::Save,
        Some("Save"),
        Some("Cancel"),
    );
    // Start in the open file's folder, suggesting its name. GTK's save mode
    // asks before replacing an existing file.
    if let Some(path) = &current {
        if let Some(parent) = path.parent() {
            let _ = chooser.set_current_folder(Some(&gio::File::for_path(parent)));
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            chooser.set_current_name(name);
        }
    }
    chooser.connect_response(move |chooser, response| {
        if response == ResponseType::Accept {
            if let Some(path) = chooser.file().and_then(|file| file.path()) {
                if let Err(error) = state.save_as(path, &grid) {
                    let inner = state.inner.borrow();
                    set_status(&inner, &format!("Save As failed: {error}"));
                }
            }
        }
        chooser.destroy();
    });
    chooser.show();
}

#[cfg(test)]
mod m4_search_tests {
    use super::*;

    #[test]
    fn forward_backward_wrap_and_wildcard_offsets() {
        let data = b"AB--AB--AC";
        let pattern = SearchPattern::Bytes(vec![Some(b'A'), Some(b'B')]);
        assert_eq!(
            locate_pattern_in_bytes(data, &pattern, 0, SearchDirection::Forward, false),
            Some((4, false))
        );
        assert_eq!(
            locate_pattern_in_bytes(data, &pattern, 5, SearchDirection::Backward, false),
            Some((4, false))
        );
        assert_eq!(
            locate_pattern_in_bytes(data, &pattern, 8, SearchDirection::Forward, true),
            Some((0, true))
        );
        let wildcard = SearchPattern::Bytes(vec![Some(b'A'), None]);
        assert_eq!(
            locate_pattern_in_bytes(data, &wildcard, 7, SearchDirection::Forward, false),
            Some((8, false))
        );
    }
}

fn search_mode_from_combo(combo: &Option<gtk::ComboBoxText>) -> SearchMode {
    match combo
        .as_ref()
        .and_then(|c| c.active_id())
        .as_deref()
    {
        Some("text") => SearchMode::Text,
        _ => SearchMode::Hex,
    }
}

fn parse_search_pattern_for_mode(text: &str, mode: SearchMode) -> Result<SearchPattern, String> {
    match mode {
        SearchMode::Hex => parse_search_pattern(text),
        SearchMode::Text => {
            if text.is_empty() {
                return Err("Enter text to search".into());
            }
            Ok(SearchPattern::Ascii(text.as_bytes().to_vec()))
        }
    }
}

fn parse_search_pattern(text: &str) -> Result<SearchPattern, String> {
    let text = text.trim();
    if let Some(ascii) = text
        .strip_prefix("ascii:")
        .or_else(|| text.strip_prefix("ASCII:"))
    {
        if ascii.is_empty() {
            return Err("ASCII search text cannot be empty".into());
        }
        return Ok(SearchPattern::Ascii(ascii.as_bytes().to_vec()));
    }
    let tokens: Vec<_> = text
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return Err("Enter bytes like 48 65, or use ascii:text".into());
    }
    let mut bytes = Vec::with_capacity(tokens.len());
    for token in tokens {
        if token == "??" || token == "**" {
            bytes.push(None);
        } else if token.len() >= 2
            && token.len() % 2 == 0
            && token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            // Hex digits may be written compactly (`58F5`) or split by spaces
            // and underscores (`58 F5`); both must yield the same byte run.
            for pair in token.as_bytes().chunks_exact(2) {
                let pair = std::str::from_utf8(pair).map_err(|_| "Invalid hex byte".to_string())?;
                bytes.push(Some(
                    u8::from_str_radix(pair, 16).map_err(|_| "Invalid hex byte".to_string())?,
                ));
            }
        } else {
            return Err(format!(
                "Invalid byte token '{token}'; use hex pairs like 58F5, `58 F5`, or ??"
            ));
        }
    }
    Ok(SearchPattern::Bytes(bytes))
}

#[cfg(test)]
fn matches_at(hay: &[u8], at: usize, pattern: &[Option<u8>]) -> bool {
    at.checked_add(pattern.len())
        .is_some_and(|end| end <= hay.len())
        && pattern
            .iter()
            .enumerate()
            .all(|(i, byte)| byte.is_none_or(|b| hay[at + i] == b))
}

#[cfg(test)]
mod feature_tests {
    use super::*;

    #[test]
    fn search_mode_text_treats_input_as_ascii() {
        assert_eq!(
            parse_search_pattern_for_mode("Hello", SearchMode::Text).unwrap(),
            SearchPattern::Ascii(b"Hello".to_vec())
        );
        // In text mode, "48 65" is searched as literal text, not hex bytes.
        assert_eq!(
            parse_search_pattern_for_mode("48 65", SearchMode::Text).unwrap(),
            SearchPattern::Ascii(b"48 65".to_vec())
        );
        assert!(parse_search_pattern_for_mode("", SearchMode::Text).is_err());
    }

    #[test]
    fn search_mode_hex_keeps_hex_parsing() {
        assert_eq!(
            parse_search_pattern_for_mode("48 65", SearchMode::Hex).unwrap(),
            SearchPattern::Bytes(vec![Some(0x48), Some(0x65)])
        );
    }

    #[test]
    fn hex_bytes_round_trip_for_copy_paste() {
        let bytes = vec![0x00u8, 0x48, 0xFF, 0x0A];
        let text = format_hex_bytes(&bytes);
        assert_eq!(text, "00 48 FF 0A");
        assert_eq!(parse_hex_bytes(&text).unwrap(), bytes);
        assert_eq!(parse_hex_bytes("0048ff0a").unwrap(), bytes);
        assert_eq!(parse_hex_bytes("0x00 48 FF 0A").unwrap(), bytes);
        assert!(parse_hex_bytes("GG").is_err());
        assert!(parse_hex_bytes("").is_err());
    }

    #[test]
    fn settings_defaults_old_config_and_round_trip() {
        let defaults = AppSettings::default();
        assert!(defaults.paste_overflow_warning);
        assert!(defaults.paste_overflow_insert_after);
        // A pre-existing config without the new paste keys stays compatible
        // and gets the documented on/on defaults.
        let old = AppSettings::from_text(
            "backup_on_save=1\nedit_mode_by_default=1\ndisabled_plugins=xor\nwindow_width=900\nwindow_height=600\n",
        );
        assert!(old.backup_on_save);
        assert!(old.edit_mode_by_default);
        assert!(old.paste_overflow_warning);
        assert!(old.paste_overflow_insert_after);
        assert_eq!(old.disabled_plugins, vec!["xor".to_string()]);
        assert_eq!((old.window_width, old.window_height), (900, 600));

        let custom = AppSettings {
            backup_on_save: true,
            paste_overflow_warning: false,
            paste_overflow_insert_after: false,
            disabled_plugins: vec!["comments".to_string()],
            window_width: 1200,
            window_height: 800,
            ..Default::default()
        };
        let parsed = AppSettings::from_text(&custom.to_text());
        assert_eq!(parsed, custom);
        let explicit = AppSettings::from_text(
            "paste_overflow_warning=false\npaste_overflow_insert_after=0\n",
        );
        assert!(!explicit.paste_overflow_warning);
        assert!(!explicit.paste_overflow_insert_after);
    }

    #[test]
    fn paste_plan_covers_insert_prefix_overflow_and_empty_file() {
        use PasteAction::Replace;
        // No selection: insert BEFORE the caret byte (or at 0 in an empty file).
        assert_eq!(
            plan_paste(5, None, 2, 3, true, true).unwrap(),
            PastePlan::Apply(Replace {
                offset: 2,
                remove_len: 0,
                insert_len: 3
            })
        );
        assert_eq!(
            plan_paste(0, None, 0, 4, true, true).unwrap(),
            PastePlan::Apply(Replace {
                offset: 0,
                remove_len: 0,
                insert_len: 4
            })
        );
        // Shorter/equal clipboard over a selection: overwrite only the prefix,
        // no warning and no resize.
        assert_eq!(
            plan_paste(10, Some((2, 5)), 0, 2, true, true).unwrap(),
            PastePlan::Apply(Replace {
                offset: 2,
                remove_len: 2,
                insert_len: 2
            })
        );
        assert_eq!(
            plan_paste(10, Some((2, 5)), 0, 4, true, true).unwrap(),
            PastePlan::Apply(Replace {
                offset: 2,
                remove_len: 4,
                insert_len: 4
            })
        );
        // Longer clipboard: warning asks; disabled warning follows the setting.
        assert_eq!(
            plan_paste(10, Some((2, 5)), 0, 7, true, true).unwrap(),
            PastePlan::AskOverflow {
                start: 2,
                selection_len: 4,
                clipboard_len: 7
            }
        );
        assert_eq!(
            plan_paste(10, Some((2, 5)), 0, 7, false, true).unwrap(),
            PastePlan::Apply(Replace {
                offset: 2,
                remove_len: 4,
                insert_len: 7
            })
        );
        assert_eq!(
            plan_paste(10, Some((2, 5)), 0, 7, false, false).unwrap(),
            PastePlan::Apply(Replace {
                offset: 2,
                remove_len: 4,
                insert_len: 4
            })
        );
        assert_eq!(
            resolve_overflow_action(2, 4, 7, true),
            Replace {
                offset: 2,
                remove_len: 4,
                insert_len: 7
            }
        );
        assert_eq!(
            resolve_overflow_action(2, 4, 7, false),
            Replace {
                offset: 2,
                remove_len: 4,
                insert_len: 4
            }
        );
        // Invalid plans are rejected before touching the document.
        assert!(plan_paste(0, None, 0, 0, true, true).is_err());
        assert!(plan_paste(10, Some((2, 10)), 0, 1, true, true).is_err());
        assert!(plan_paste(10, Some((6, 2)), 0, 1, true, true).is_err());
    }

    #[test]
    fn bookmarks_shift_or_drop_on_structural_edits() {
        let mut bookmarks = vec![1, 3, 4, 8, 9];
        // Insert 2 bytes at offset 3: offsets at/after insertion shift; earlier
        // ones are untouched; result stays sorted/deduplicated.
        shift_bookmarks(&mut bookmarks, 3, 0, 2, 12);
        assert_eq!(bookmarks, vec![1, 5, 6, 10, 11]);
        // Delete offsets 4..=8 in the new 12-byte view: bookmarks inside the
        // removed range are dropped, later offsets shift left, clamped in range.
        let mut bookmarks = vec![1, 5, 6, 8, 9, 11];
        shift_bookmarks(&mut bookmarks, 4, 5, 0, 7);
        assert_eq!(bookmarks, vec![1, 4, 6]);
        // Deleting to an empty document clears everything.
        let mut bookmarks = vec![0, 2];
        shift_bookmarks(&mut bookmarks, 0, 3, 0, 0);
        assert!(bookmarks.is_empty());
    }
}

#[cfg(test)]
mod search_parser_tests {
    use super::*;

    #[test]
    fn parses_hex_wildcards_and_ascii() {
        assert_eq!(
            parse_search_pattern("48 65 ??_6C"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x48),
                Some(0x65),
                None,
                Some(0x6c)
            ]))
        );
        assert_eq!(
            parse_search_pattern("ascii:Hello"),
            Ok(SearchPattern::Ascii(b"Hello".to_vec()))
        );
        assert!(parse_search_pattern("4").is_err());
        assert!(parse_search_pattern("gg").is_err());
        assert!(parse_search_pattern("ascii:").is_err());
    }

    // BUG-1: a contiguous even-length hex run is a byte sequence, not an
    // invalid token. Spaces between bytes stay optional.
    #[test]
    fn parses_compact_hex_runs_as_byte_pairs() {
        assert_eq!(
            parse_search_pattern("58F5"),
            Ok(SearchPattern::Bytes(vec![Some(0x58), Some(0xf5)]))
        );
        assert_eq!(
            parse_search_pattern("58F590"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                Some(0x90)
            ]))
        );
        assert_eq!(
            parse_search_pattern("58F5 90"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                Some(0x90)
            ]))
        );
        assert_eq!(
            parse_search_pattern("58f5_90"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                Some(0x90)
            ]))
        );
        // Wildcard tokens stay whole-token wildcards.
        assert_eq!(
            parse_search_pattern("58F5 ?? **"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                None,
                None
            ]))
        );
        // Odd-length and non-hex runs remain errors.
        assert!(parse_search_pattern("58F").is_err());
        assert!(parse_search_pattern("58F5G").is_err());
        assert!(parse_search_pattern("F").is_err());
    }

    #[test]
    fn wildcard_matcher_checks_bounds_and_literals() {
        let p = [Some(b'a'), None, Some(b'c')];
        assert!(matches_at(b"abc", 0, &p));
        assert!(!matches_at(
            b"axc",
            0,
            &[Some(b'a'), Some(b'b'), Some(b'c')]
        ));
        assert!(!matches_at(b"ab", 0, &p));
    }
}

#[cfg(test)]
mod render_geometry_tests {
    use super::*;

    // Headless guard for the highlight coordinate space: glyphs are laid out
    // with their top at `row_top`, so the highlight band must stay inside
    // [row_top, row_top + ROW_HEIGHT] instead of drifting one line up.
    #[test]
    fn highlight_band_stays_inside_the_row_it_marks() {
        let row_top = TOP_PAD + ROW_HEIGHT * 2.0;
        let (band_top, band_height) = row_highlight_band(row_top);
        assert!(band_top >= row_top, "band starts above its row");
        assert!(
            band_top + band_height <= row_top + ROW_HEIGHT,
            "band spills into the next row"
        );
        assert!(band_height >= ROW_HEIGHT / 2.0, "band too small to see");
    }

    // BUG-2: the fixed 25px cell width drifted from the real glyph advance, so
    // the separator space between bytes became selectable and the selection box
    // no longer matched the two hex digits. Hit testing and highlight geometry
    // must be derived from the measured advance.
    #[test]
    fn hex_hit_rejects_separator_and_maps_nibbles() {
        let m = GridMetrics::from_advance(6.0); // 2 digits = 12px, stride = 18px
        assert_eq!(m.hex_hit(0.0), Some((0, true)));
        assert_eq!(m.hex_hit(5.9), Some((0, true)));
        assert_eq!(m.hex_hit(6.0), Some((0, false)));
        assert_eq!(m.hex_hit(11.9), Some((0, false)));
        // The separator space after "HH" is not part of either byte.
        assert_eq!(m.hex_hit(12.0), None);
        assert_eq!(m.hex_hit(17.9), None);
        // Next byte starts at stride.
        assert_eq!(m.hex_hit(18.0), Some((1, true)));
        assert_eq!(m.hex_hit(24.0), Some((1, false)));
        // Past the last column.
        let last_start = m.byte_stride() * 15.0;
        assert_eq!(m.hex_hit(last_start), Some((15, true)));
        assert_eq!(m.hex_hit(last_start + 6.0), Some((15, false)));
        assert_eq!(m.hex_hit(last_start + 12.0), None);
        assert_eq!(m.hex_hit(m.byte_stride() * 16.0), None);
        assert_eq!(m.hex_hit(-0.1), None);
    }

    #[test]
    fn byte_box_covers_two_digits_not_separator() {
        let m = GridMetrics::from_advance(6.6);
        let byte_width = m.byte_width();
        let stride = m.byte_stride();
        assert!((byte_width - 13.2).abs() < 0.01);
        assert!((stride - 19.8).abs() < 0.01);
        // The highlight for a whole byte must cover exactly the two glyphs.
        assert!(byte_width < stride);
        // Column positions are stride-aligned, so they do not drift.
        assert!((m.byte_x(15) - 15.0 * stride).abs() < 0.01);
        assert!((m.ascii_x() - 16.0 * stride - ASCII_GAP).abs() < 0.01);
    }
}

#[derive(Clone)]
struct HexGrid {
    widget: HexGridWidget,
}

impl HexGrid {
    fn new(app_state: AppState) -> Self {
        let widget = imp::HexGridWidget::create(app_state);
        Self { widget }
    }

    fn queue_draw(&self) {
        self.widget.queue_draw();
    }
}

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct HexGridWidget {
        pub app_state: RefCell<Option<AppState>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for HexGridWidget {
        const NAME: &'static str = "HexForgeGrid";
        type Type = super::HexGridWidget;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Buildable,);
    }

    impl ObjectImpl for HexGridWidget {}

    impl gtk::subclass::buildable::BuildableImpl for HexGridWidget {}

    impl WidgetImpl for HexGridWidget {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            match orientation {
                // Minimum is small so the window can shrink; natural is wide enough
                // for the comment column. The ScrolledWindow provides horizontal scroll.
                gtk::Orientation::Horizontal => (400, 1400, -1, -1),
                // The widget is virtual: never make its natural height depend on
                // file length. Scrolling is in row units through GtkAdjustment.
                gtk::Orientation::Vertical => (200, 480, -1, -1),
                _ => unreachable!(),
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let width = widget.width().max(1) as f32;
            let height = widget.height().max(1) as f32;
            let rect = gtk::graphene::Rect::new(0.0, 0.0, width, height);
            snapshot.push_clip(&rect);
            // The active XML theme owns the grid background. `style_context()
            // .color()` is the *foreground* colour, so it must never fill the
            // background (that made the bytes invisible); fall back to the
            // widget theme's background colour only when no app state is
            // attached to this widget.
            let state = self.app_state.borrow();
            let bg = state
                .as_ref()
                .map(|app| app.inner.borrow().theme.background.to_gdk())
                .unwrap_or_else(|| {
                    widget
                        .style_context()
                        .lookup_color("theme_bg_color")
                        .unwrap_or(gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0))
                });
            snapshot.append_color(&bg, &rect);
            if let Some(state) = state.as_ref() {
                super::snapshot_hex_grid(&widget, snapshot, state);
            }
            snapshot.pop();
        }
    }

    impl HexGridWidget {
        pub fn create(state: AppState) -> super::HexGridWidget {
            let widget: super::HexGridWidget = glib::Object::new();
            *widget.imp().app_state.borrow_mut() = Some(state.clone());
            let keys = gtk::EventControllerKey::new();
            let weak = widget.downgrade();
            keys.connect_key_pressed(move |_, key, _, mods| {
                if let Some(widget) = weak.upgrade() {
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        if super::handle_key(&state, &widget, key, mods) {
                            return glib::Propagation::Stop;
                        }
                    }
                }
                glib::Propagation::Proceed
            });
            widget.add_controller(keys);

            let click = gtk::GestureClick::new();
            let weak = widget.downgrade();
            click.connect_pressed(move |gesture, _, x, y| {
                if let Some(widget) = weak.upgrade() {
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        let shift = gesture
                            .current_event_state()
                            .contains(gtk::gdk::ModifierType::SHIFT_MASK);
                        super::handle_click(&state, &widget, x as f32, y as f32, shift);
                    }
                }
            });
            widget.add_controller(click);

            // Right-click context menu (Copy/Paste) for feature 3.
            let right_click = gtk::GestureClick::new();
            right_click.set_button(3);
            let weak_menu = widget.downgrade();
            right_click.connect_pressed(move |_gesture, _, x, y| {
                if let Some(widget) = weak_menu.upgrade() {
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        super::handle_click(&state, &widget, x as f32, y as f32, false);
                        let menu = gio::Menu::new();
                        let edit_menu = gio::Menu::new();
                        edit_menu.append(Some("Copy"), Some("hex.copy"));
                        edit_menu.append(Some("Paste"), Some("hex.paste"));
                        menu.append_section(None, &edit_menu);
                        let pop = gtk::PopoverMenu::from_model(Some(&menu));
                        pop.set_parent(&widget);
                        pop.set_has_arrow(false);
                        pop.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                        pop.popup();
                    }
                }
            });
            widget.add_controller(right_click);
            widget
        }
    }
}

glib::wrapper! {
    pub struct HexGridWidget(ObjectSubclass<imp::HexGridWidget>) @extends Widget, @implements gtk::Buildable, gtk::ConstraintTarget;
}

mod disasm_imp {
    use super::*;

    #[derive(Default)]
    pub struct DisasmWidget {
        pub app_state: RefCell<Option<AppState>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for DisasmWidget {
        const NAME: &'static str = "HexForgeDisasm";
        type Type = super::DisasmWidget;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Buildable,);
    }

    impl ObjectImpl for DisasmWidget {}

    impl gtk::subclass::buildable::BuildableImpl for DisasmWidget {}

    impl WidgetImpl for DisasmWidget {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            match orientation {
                gtk::Orientation::Horizontal => (300, 900, -1, -1),
                gtk::Orientation::Vertical => (80, 200, -1, -1),
                _ => unreachable!(),
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let width = widget.width().max(1) as f32;
            let height = widget.height().max(1) as f32;
            let rect = gtk::graphene::Rect::new(0.0, 0.0, width, height);
            snapshot.push_clip(&rect);
            let state = self.app_state.borrow();
            let bg = state
                .as_ref()
                .map(|app| app.inner.borrow().theme.background.to_gdk())
                .unwrap_or_else(|| {
                    widget
                        .style_context()
                        .lookup_color("theme_bg_color")
                        .unwrap_or(gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0))
                });
            snapshot.append_color(&bg, &rect);
            if let Some(app) = state.as_ref() {
                super::snapshot_disasm(&widget, snapshot, app);
            }
            snapshot.pop();
        }
    }

    impl DisasmWidget {
        pub fn create(state: AppState) -> super::DisasmWidget {
            let widget: super::DisasmWidget = glib::Object::new();
            *widget.imp().app_state.borrow_mut() = Some(state.clone());

            let click = gtk::GestureClick::new();
            let weak = widget.downgrade();
            click.connect_pressed(move |_, _, _, y| {
                if let Some(widget) = weak.upgrade() {
                    widget.grab_focus();
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        super::handle_disasm_click(&state, y as f32);
                    }
                }
            });
            widget.add_controller(click);

            // Enter follows a direct branch/call to its target; other keys
            // fall through to the hex grid navigation so clicking the pane
            // does not strand keyboard navigation.
            let keys = gtk::EventControllerKey::new();
            let weak_keys = widget.downgrade();
            keys.connect_key_pressed(move |_, key, _, mods| {
                let Some(widget) = weak_keys.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let Some(state) = widget.imp().app_state.borrow().as_ref().cloned() else {
                    return glib::Propagation::Proceed;
                };
                if (key == gtk::gdk::Key::Return || key == gtk::gdk::Key::KP_Enter)
                    && !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                {
                    let idx = state.disasm_line_index_for_caret();
                    state.disasm_follow_target(idx);
                    return glib::Propagation::Stop;
                }
                let grid_widget = state.inner.borrow().grid_widget.clone();
                if let Some(grid_widget) = grid_widget {
                    if super::handle_key(&state, &grid_widget, key, mods) {
                        grid_widget.queue_draw();
                        return glib::Propagation::Stop;
                    }
                }
                glib::Propagation::Proceed
            });
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            widget.add_controller(keys);

            widget.set_focusable(true);
            widget
        }
    }
}

glib::wrapper! {
    pub struct DisasmWidget(ObjectSubclass<disasm_imp::DisasmWidget>) @extends Widget, @implements gtk::Buildable, gtk::ConstraintTarget;
}

/// Render the decoded instruction lines of the disassembly pane.
fn snapshot_disasm(widget: &DisasmWidget, snapshot: &gtk::Snapshot, app: &AppState) {
    let state = app.inner.borrow();
    let height = widget.height().max(1) as f32;
    let theme = &state.theme;
    let fg = theme.foreground.to_gdk();
    let caret_bg = theme.caret.to_gdk();
    let line_bg = theme.selection_range.to_gdk();
    let font = mono_font_description();
    let layout = widget.create_pango_layout(None);
    layout.set_font_description(Some(&font));
    let visible = (height / DISASM_LINE_HEIGHT).floor() as u64 + 1;
    let top = state.disasm_top_line;
    let caret = state.caret;
    let caret_idx = state
        .disasm_lines
        .iter()
        .position(|l| caret >= l.offset && caret < l.offset + l.len as u64);

    for i in 0..visible {
        let idx = top.saturating_add(i);
        let Some(line) = state.disasm_lines.get(idx as usize) else {
            break;
        };
        let y = DISASM_LINE_HEIGHT * i as f32;
        let is_caret = caret_idx == Some(idx as usize);
        if is_caret {
            let rect = gtk::graphene::Rect::new(
                0.0,
                y + 1.0,
                widget.width().max(1) as f32,
                DISASM_LINE_HEIGHT - 2.0,
            );
            snapshot.append_color(&line_bg, &rect);
            let accent = gtk::graphene::Rect::new(0.0, y + 1.0, 3.0, DISASM_LINE_HEIGHT - 2.0);
            snapshot.append_color(&caret_bg, &accent);
        }
        layout.set_text(&line.text);
        snapshot.save();
        snapshot.translate(&gtk::graphene::Point::new(LEFT_PAD, y));
        snapshot.append_layout(&layout, &fg);
        snapshot.restore();
    }
}

/// Map a click's y coordinate to a disassembly line and move the hex caret.
fn handle_disasm_click(app: &AppState, y: f32) {
    let offset = {
        let st = app.inner.borrow();
        let idx = (y / DISASM_LINE_HEIGHT).floor() as u64 + st.disasm_top_line;
        st.disasm_lines.get(idx as usize).map(|l| l.offset)
    };
    if let Some(offset) = offset {
        app.disasm_follow_caret(offset);
    }
}

/// Horizontal geometry of the hex and ASCII columns, measured from the font the
/// grid actually draws with. The glyph advance is not an integer, so a
/// hard-coded cell width drifts across the row: by the last column the
/// selection box no longer sits on its byte and the space between byte pairs
/// becomes selectable. Every hit test and every horizontal highlight rect must
/// go through this struct.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GridMetrics {
    advance: f32,
}

impl GridMetrics {
    /// Each byte is drawn as `HH` followed by one separator space.
    const BYTE_CHARS: f32 = 3.0;

    fn from_advance(advance: f32) -> Self {
        Self { advance }
    }

    fn char_width(self) -> f32 {
        self.advance
    }

    fn byte_stride(self) -> f32 {
        self.advance * Self::BYTE_CHARS
    }

    /// Width of the two hex digits that make up one byte, excluding the
    /// separator space after them.
    fn byte_width(self) -> f32 {
        self.advance * 2.0
    }

    fn byte_x(self, column: usize) -> f32 {
        column as f32 * self.byte_stride()
    }

    /// Offset of the ASCII column from the first hex digit.
    fn ascii_x(self) -> f32 {
        self.byte_stride() * BYTES_PER_ROW as f32 + ASCII_GAP
    }

    /// Maps an x offset from the first hex digit to `(column, high_nibble)`.
    /// The separator space between bytes is not part of a cell and maps to
    /// `None` instead of selecting the neighbouring byte.
    fn hex_hit(self, x: f32) -> Option<(usize, bool)> {
        if x < 0.0 {
            return None;
        }
        let column = (x / self.byte_stride()).floor() as usize;
        if column >= BYTES_PER_ROW {
            return None;
        }
        let offset = x - self.byte_x(column);
        if offset < self.char_width() {
            Some((column, true))
        } else if offset < self.byte_width() {
            Some((column, false))
        } else {
            None
        }
    }

    /// Maps an x offset from the first ASCII character to its column.
    fn ascii_hit(self, x: f32) -> Option<usize> {
        let x = x - self.ascii_x();
        if x < 0.0 {
            return None;
        }
        let column = (x / self.char_width()).floor() as usize;
        (column < BYTES_PER_ROW).then_some(column)
    }
}

fn mono_font_description() -> pango::FontDescription {
    pango::FontDescription::from_string(MONO_FONT)
}

/// Measures the monospace advance with the same font `snapshot_hex_grid` draws
/// with, so hit testing, boxes, and glyphs share one coordinate space.
fn grid_metrics(widget: &HexGridWidget) -> GridMetrics {
    let layout = widget.create_pango_layout(None);
    layout.set_font_description(Some(&mono_font_description()));
    layout.set_text("0000000000000000");
    let (_, logical) = layout.extents();
    GridMetrics::from_advance(
        logical.width() as f32 / pango::SCALE as f32 / BYTES_PER_ROW as f32,
    )
}

fn handle_click(app: &AppState, widget: &HexGridWidget, x: f32, y: f32, shift: bool) {
    let mut state = app.inner.borrow_mut();
    if state.file_len == 0 || y < TOP_PAD + ROW_HEIGHT {
        return;
    }
    let visible_row = ((y - TOP_PAD - ROW_HEIGHT * 2.0).max(0.0) / ROW_HEIGHT).floor() as u64;
    let row = state.top_row.saturating_add(visible_row);
    let metrics = grid_metrics(widget);
    let x = x - LEFT_PAD - GUTTER_WIDTH;
    let (column, nibble_high, pane) = if x < metrics.ascii_x() {
        match metrics.hex_hit(x) {
            Some((column, nibble_high)) => (column, nibble_high, CaretPane::Hex),
            // Gutter, the separator spaces between byte pairs, and the gap
            // before the ASCII column are not selectable.
            None => return,
        }
    } else {
        match metrics.ascii_hit(x) {
            Some(column) => (column, true, CaretPane::Ascii),
            None => return,
        }
    };
    let new_caret = (row * BYTES_PER_ROW as u64 + column as u64).min(state.file_len - 1);
    if shift {
        if state.selection_anchor.is_none() {
            state.selection_anchor = Some(state.caret);
        }
    } else {
        state.selection_anchor = None;
    }
    state.caret = new_caret;
    state.nibble_high = nibble_high;
    state.caret_pane = pane;
    let sel = selection_range(&state);
    let status = match sel {
        Some((a, b)) if a != b => format!(
            "Offset 0x{:X} ({}) — selection 0x{:X}..0x{:X} ({} bytes)",
            state.caret,
            state.caret,
            a,
            b,
            b - a + 1
        ),
        _ => format!("Offset 0x{:X} ({})", state.caret, state.caret),
    };
    set_status(&state, &status);
    drop(state);
    widget.grab_focus();
    widget.queue_draw();
    app.refresh_inspector();
}

/// Vertical band of the row whose glyph layout is drawn with its top at
/// `row_top`. The glyphs and the highlight must share one coordinate space:
/// layout origins are top-left, so the band starts at the row top (with a
/// one-pixel inset) instead of one line above it.
fn row_highlight_band(row_top: f32) -> (f32, f32) {
    (row_top + 1.0, ROW_HEIGHT - 2.0)
}

fn snapshot_hex_grid(widget: &HexGridWidget, snapshot: &gtk::Snapshot, app: &AppState) {
    let state = app.inner.borrow();
    let width = widget.width().max(1) as f32;
    let height = widget.height().max(1) as f32;
    let visible_rows =
        ((height - TOP_PAD - ROW_HEIGHT * 2.0).max(0.0) / ROW_HEIGHT).ceil() as u64 + 1;
    let document = state.document.clone();
    let top = state.top_row;
    let file_len = state.file_len;
    // All grid colours come from the active XML theme (Settings, Appearance).
    let theme = &state.theme;
    let cell_color = theme.foreground.to_gdk();
    let muted = theme.offset.to_gdk();
    let selected_bg = theme.caret.to_gdk();
    let range_bg = theme.selection_range.to_gdk();
    let search_bg = theme.search_highlight.to_gdk();
    let mut bytes = [0u8; BYTES_PER_ROW];
    let font = mono_font_description();
    let hex_layout = widget.create_pango_layout(None);
    hex_layout.set_font_description(Some(&font));
    let ascii_layout = widget.create_pango_layout(None);
    ascii_layout.set_font_description(Some(&font));
    let offset_layout = widget.create_pango_layout(None);
    offset_layout.set_font_description(Some(&font));

    let x_hex = LEFT_PAD + GUTTER_WIDTH;
    let metrics = grid_metrics(widget);
    let x_ascii = x_hex + metrics.ascii_x();
    let show_comments = state.plugin_manager.has_enabled_annotation_plugin() || !state.plugin_annotations.is_empty();
    let x_comment = x_ascii + (BYTES_PER_ROW as f32) * metrics.char_width() + ASCII_GAP;
    let header = if show_comments {
        "Offset     00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F     ASCII            Comment"
    } else {
        "Offset     00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F     ASCII"
    };
    offset_layout.set_text(header);
    snapshot.save();
    snapshot.translate(&gtk::graphene::Point::new(LEFT_PAD, TOP_PAD + ROW_HEIGHT));
    snapshot.append_layout(&offset_layout, &muted);
    snapshot.restore();
    let sel = selection_range(&state);

    for visible in 0..visible_rows {
        let row = top.saturating_add(visible);
        let offset = row.saturating_mul(BYTES_PER_ROW as u64);
        if offset >= file_len {
            break;
        }
        bytes.fill(0);
        let valid = if let Some(document) = &document {
            document
                .lock()
                .ok()
                .and_then(|d| d.read_at(offset, &mut bytes).ok())
                .unwrap_or(0)
        } else {
            0
        };
        let y = TOP_PAD + ROW_HEIGHT * (visible as f32 + 2.0);
        let (band_top, band_height) = row_highlight_band(y);

        // Multi-byte selection highlight (both columns).
        if let Some((a, b)) = sel {
            for col in 0..BYTES_PER_ROW {
                let byte_off = offset + col as u64;
                if byte_off < a || byte_off > b || byte_off >= file_len {
                    continue;
                }
                let hex_rect = gtk::graphene::Rect::new(
                    x_hex + metrics.byte_x(col),
                    band_top,
                    metrics.byte_width(),
                    band_height,
                );
                snapshot.append_color(&range_bg, &hex_rect);
                let ascii_rect = gtk::graphene::Rect::new(
                    x_ascii + col as f32 * metrics.char_width(),
                    band_top,
                    metrics.char_width(),
                    band_height,
                );
                snapshot.append_color(&range_bg, &ascii_rect);
            }
        }

        if let Some(found) = state.highlighter {
            if found / BYTES_PER_ROW as u64 == row {
                let col = (found % BYTES_PER_ROW as u64) as usize;
                let rect = gtk::graphene::Rect::new(
                    x_hex + metrics.byte_x(col),
                    band_top,
                    metrics.byte_width(),
                    band_height,
                );
                snapshot.append_color(&search_bg, &rect);
            }
        }
        let caret_row = state.caret / BYTES_PER_ROW as u64;
        let caret_col = (state.caret % BYTES_PER_ROW as u64) as usize;
        if caret_row == row {
            match state.caret_pane {
                CaretPane::Hex => {
                    let nibble_x = if state.nibble_high { 0.0 } else { metrics.char_width() };
                    let rect = gtk::graphene::Rect::new(
                        x_hex + metrics.byte_x(caret_col) + nibble_x,
                        band_top,
                        metrics.char_width(),
                        band_height,
                    );
                    snapshot.append_color(&selected_bg, &rect);
                }
                CaretPane::Ascii => {
                    let rect = gtk::graphene::Rect::new(
                        x_ascii + caret_col as f32 * metrics.char_width(),
                        band_top,
                        metrics.char_width(),
                        band_height,
                    );
                    snapshot.append_color(&selected_bg, &rect);
                }
            }
        }

        offset_layout.set_text(&format!("{offset:08X}"));
        snapshot.save();
        snapshot.translate(&gtk::graphene::Point::new(LEFT_PAD, y));
        snapshot.append_layout(&offset_layout, &muted);
        snapshot.restore();

        let mut hex = String::with_capacity(BYTES_PER_ROW * 3);
        let mut ascii = String::with_capacity(BYTES_PER_ROW);
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for (i, byte) in bytes.iter().enumerate() {
            if i > 0 {
                hex.push(' ');
            }
            hex.push(HEX[(byte >> 4) as usize] as char);
            hex.push(HEX[(byte & 0x0f) as usize] as char);
            ascii.push(if i < valid && (0x20..=0x7e).contains(byte) {
                *byte as char
            } else {
                '.'
            });
        }
        hex_layout.set_text(&hex);
        ascii_layout.set_text(&ascii);
        // Optional per-byte-class colours from the theme. Pango attributes
        // only change glyph colour, not advance, so hit testing and the
        // highlight geometry above are unaffected. Glyphs past the valid
        // bytes (EOF padding) keep the base colour.
        if theme.has_byte_colors() && valid > 0 {
            let hex_attrs = gtk::pango::AttrList::new();
            let ascii_attrs = gtk::pango::AttrList::new();
            for (i, byte) in bytes.iter().take(valid).enumerate() {
                if let Some(color) = theme.byte_color(classify(*byte)) {
                    let (r, g, b) = color.rgb16();
                    let mut hex_attr = gtk::pango::AttrColor::new_foreground(r, g, b);
                    hex_attr.set_start_index((i * 3) as u32);
                    hex_attr.set_end_index((i * 3 + 2) as u32);
                    hex_attrs.insert(hex_attr);
                    let mut ascii_attr = gtk::pango::AttrColor::new_foreground(r, g, b);
                    ascii_attr.set_start_index(i as u32);
                    ascii_attr.set_end_index((i + 1) as u32);
                    ascii_attrs.insert(ascii_attr);
                }
            }
            hex_layout.set_attributes(Some(&hex_attrs));
            ascii_layout.set_attributes(Some(&ascii_attrs));
        } else {
            hex_layout.set_attributes(None);
            ascii_layout.set_attributes(None);
        }

        snapshot.save();
        snapshot.translate(&gtk::graphene::Point::new(x_hex, y));
        snapshot.append_layout(&hex_layout, &cell_color);
        snapshot.restore();
        snapshot.save();
        snapshot.translate(&gtk::graphene::Point::new(x_ascii, y));
        snapshot.append_layout(&ascii_layout, &cell_color);
        snapshot.restore();

        if show_comments {
            let mut entries: Vec<(usize, String)> = Vec::new();
            for col in 0..BYTES_PER_ROW {
                let byte_off = offset + col as u64;
                if byte_off >= file_len {
                    break;
                }
                if let Some(comment) = state.plugin_annotations.get(&byte_off) {
                    if !comment.is_empty() {
                        entries.push((col, comment.clone()));
                    }
                }
            }
            if !entries.is_empty() {
                let comment_text = if entries.len() == 1 {
                    entries[0].1.clone()
                } else {
                    entries
                        .iter()
                        .map(|(c, t)| format!("{c:02X}:{t}"))
                        .collect::<Vec<_>>()
                        .join(" | ")
                };
                // Truncate to avoid absurdly wide rendering.
                let max_chars = 80usize;
                let truncated: String = comment_text.chars().take(max_chars).collect();
                let comment_layout = widget.create_pango_layout(None);
                comment_layout.set_font_description(Some(&font));
                if truncated.chars().count() < comment_text.chars().count() {
                    comment_layout.set_text(&format!("{truncated}…"));
                } else {
                    comment_layout.set_text(&truncated);
                }
                let comment_color = theme.comment.to_gdk();
                snapshot.save();
                snapshot.translate(&gtk::graphene::Point::new(x_comment, y));
                snapshot.append_layout(&comment_layout, &comment_color);
                snapshot.restore();
            }
        }
    }
    let _ = width;
}

fn step_find_or_search(app: &AppState, grid: &HexGrid, direction: SearchDirection) {
    let query = app
        .inner
        .borrow()
        .search_entry
        .as_ref()
        .map(|entry| entry.text().to_string())
        .unwrap_or_default();
    if app.has_search_results_for(&query) {
        app.goto_search_result(direction, grid);
    } else {
        let (mode, wrap) = {
            let state = app.inner.borrow();
            (
                search_mode_from_combo(&state.search_mode_combo),
                state
                    .wrap_check
                    .as_ref()
                    .is_some_and(|check| check.is_active()),
            )
        };
        if let Ok(pattern) = parse_search_pattern_for_mode(&query, mode) {
            if !pattern.is_empty() {
                app.search(pattern, grid, direction, wrap, false);
                app.remember_search(&query);
            }
        }
    }
}

fn handle_key(
    app: &AppState,
    widget: &HexGridWidget,
    key: Key,
    mods: gtk::gdk::ModifierType,
) -> bool {
    let mut state = app.inner.borrow_mut();
    let ctrl = mods.contains(gtk::gdk::ModifierType::CONTROL_MASK);
    let alt = mods.contains(gtk::gdk::ModifierType::ALT_MASK);
    let shift = mods.contains(gtk::gdk::ModifierType::SHIFT_MASK);
    let action = state
        .settings
        .shortcut_action_for(Shortcut::from_event(key, mods));
    if state.file_len == 0 {
        let empty_allowed = matches!(
            action,
            Some(ShortcutAction::Undo)
                | Some(ShortcutAction::Redo)
                | Some(ShortcutAction::RedoAlt)
                | Some(ShortcutAction::Copy)
                | Some(ShortcutAction::Paste)
                | Some(ShortcutAction::BookmarkToggle)
                | Some(ShortcutAction::Delete)
                | Some(ShortcutAction::Backspace)
                | Some(ShortcutAction::Comment)
        );
        if !empty_allowed {
            return false;
        }
    }
    let ascii_edit_input = state.caret_pane == CaretPane::Ascii
        && !ctrl
        && !alt
        && key.to_unicode().is_some_and(|ch| (' '..='~').contains(&ch));
    let action = if action == Some(ShortcutAction::Comment) && ascii_edit_input {
        None
    } else {
        action
    };
    let file_len = state.file_len;
    let page_size = page_rows(&state);
    let byte_column = state.caret % BYTES_PER_ROW as u64;
    let row_step = 1u64;

    match action {
        Some(ShortcutAction::Delete) => {
            drop(state);
            let grid = HexGrid { widget: widget.clone() };
            let result = app.delete_selection_or_byte(&grid);
            if let Err(error) = result {
                let st = app.inner.borrow();
                set_status(&st, &error);
            }
            app.refresh_inspector();
            return true;
        }
        Some(ShortcutAction::Backspace) => {
            drop(state);
            let grid = HexGrid { widget: widget.clone() };
            let result = app.zero_selection_or_byte(&grid);
            if let Err(error) = result {
                let st = app.inner.borrow();
                set_status(&st, &error);
            }
            app.refresh_inspector();
            return true;
        }
        Some(ShortcutAction::Undo) => {
            drop(state);
            let result = app.undo(&HexGrid { widget: widget.clone() });
            if let Err(error) = result {
                let state = app.inner.borrow();
                set_status(&state, &format!("Undo failed: {error}"));
            }
            app.refresh_inspector();
            return true;
        }
        Some(ShortcutAction::Redo) | Some(ShortcutAction::RedoAlt) => {
            drop(state);
            if let Err(error) = app.redo(&HexGrid { widget: widget.clone() }) {
                let state = app.inner.borrow();
                set_status(&state, &format!("Redo failed: {error}"));
            }
            app.refresh_inspector();
            return true;
        }
        Some(ShortcutAction::Copy) => {
            drop(state);
            match app.copy_selection_to_clipboard(widget) {
                Ok(n) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Copied {n} byte(s) as hex"));
                }
                Err(err) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Copy failed: {err}"));
                }
            }
            return true;
        }
        Some(ShortcutAction::Paste) => {
            // Paste is async in GTK4; read clipboard text then plan/apply.
            drop(state);
            let app_for_paste = app.clone();
            let grid = HexGrid { widget: widget.clone() };
            let clipboard = widget.clipboard();
            clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
                match result {
                    Ok(Some(text)) => {
                        if let Err(err) = app_for_paste.paste_hex(text.as_str(), &grid) {
                            let st = app_for_paste.inner.borrow();
                            set_status(&st, &format!("Paste failed: {err}"));
                        }
                    }
                    Ok(None) => {
                        let st = app_for_paste.inner.borrow();
                        set_status(&st, "Clipboard is empty");
                    }
                    Err(err) => {
                        let st = app_for_paste.inner.borrow();
                        set_status(&st, &format!("Paste failed: {err}"));
                    }
                }
            });
            return true;
        }
        Some(ShortcutAction::SelectAll) => {
            state.selection_anchor = Some(0);
            state.caret = file_len - 1;
            let (a, b) = (0u64, file_len - 1);
            set_status(
                &state,
                &format!("Selected 0x{a:X}..0x{b:X} ({} bytes)", b - a + 1),
            );
            drop(state);
            widget.queue_draw();
            app.refresh_inspector();
            return true;
        }
        Some(ShortcutAction::BookmarkToggle) => {
            drop(state);
            app.toggle_bookmark();
            return true;
        }
        Some(ShortcutAction::BookmarkNext) => {
            drop(state);
            app.goto_bookmark(
                SearchDirection::Forward,
                &HexGrid { widget: widget.clone() },
            );
            return true;
        }
        Some(ShortcutAction::BookmarkPrev) => {
            drop(state);
            app.goto_bookmark(
                SearchDirection::Backward,
                &HexGrid { widget: widget.clone() },
            );
            return true;
        }
        Some(ShortcutAction::FindNext) => {
            drop(state);
            let grid = HexGrid { widget: widget.clone() };
            step_find_or_search(app, &grid, SearchDirection::Forward);
            return true;
        }
        Some(ShortcutAction::FindPrev) => {
            drop(state);
            let grid = HexGrid { widget: widget.clone() };
            step_find_or_search(app, &grid, SearchDirection::Backward);
            return true;
        }
        Some(ShortcutAction::ClearSelection) => {
            state.highlighter = None;
            state.selection_anchor = None;
            set_status(
                &state,
                &format!("Offset 0x{:X} / {}", state.caret, state.caret),
            );
            drop(state);
            widget.queue_draw();
            app.refresh_inspector();
            return true;
        }
        Some(ShortcutAction::Comment) => {
            drop(state);
            if let Some(root) = widget.root() {
                if let Ok(window) = root.downcast::<ApplicationWindow>() {
                    prompt_set_comment(
                        &window,
                        app.clone(),
                        HexGrid { widget: widget.clone() },
                    );
                }
            }
            return true;
        }
        // Actions owned by window/menu accelerators (open, save, find, …).
        Some(_) => return false,
        None => {}
    }

    // ASCII pane: printable characters overwrite the whole byte (feature 2).
    if state.caret_pane == CaretPane::Ascii && !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) && !mods.contains(gtk::gdk::ModifierType::ALT_MASK) {
        if let Some(ch) = key.to_unicode() {
            if (' '..='~').contains(&ch) {
                if !state.edit_mode {
                    set_status(&state, "View mode: enable Edit Mode to edit bytes");
                    return true;
                }
                let document = state.document.clone().expect("file open implies document");
                let mut document = match document.lock() {
                    Ok(document) => document,
                    Err(_) => {
                        set_status(&state, "Document lock poisoned");
                        return true;
                    }
                };
                let before = match document.read_byte(state.caret) {
                    Ok(byte) => byte,
                    Err(error) => {
                        set_status(&state, &format!("Read failed: {error}"));
                        return true;
                    }
                };
                let after = ch as u8;
                let offset = state.caret;
                if let Err(error) = document.apply_edit(offset, before, after) {
                    set_status(&state, &format!("Edit failed: {error}"));
                    return true;
                }
                drop(document);
                state.selection_anchor = None;
                state.caret = state.caret.saturating_add(1).min(file_len - 1);
                state.nibble_high = true;
                AppState::after_document_change(&mut state, file_len, file_len, None);
                set_status(&state, &format!("Edited 0x{offset:X} = '{ch}'"));
                drop(state);
                widget.queue_draw();
                app.refresh_inspector();
                return true;
            }
        }
    }

    // Hex pane: hex digit edits a nibble.
    if state.caret_pane == CaretPane::Hex {
        if let Some(value) = key.to_unicode().and_then(|c| c.to_digit(16)) {
            if !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) && !mods.contains(gtk::gdk::ModifierType::ALT_MASK) {
                if !state.edit_mode {
                    set_status(&state, "View mode: enable Edit Mode to edit bytes");
                    return true;
                }
                let document = state.document.clone().expect("file open implies document");
                let mut document = match document.lock() {
                    Ok(document) => document,
                    Err(_) => {
                        set_status(&state, "Document lock poisoned");
                        return true;
                    }
                };
                let before = match document.read_byte(state.caret) {
                    Ok(byte) => byte,
                    Err(error) => {
                        set_status(&state, &format!("Read failed: {error}"));
                        return true;
                    }
                };
                let after = if state.nibble_high {
                    (before & 0x0f) | ((value as u8) << 4)
                } else {
                    (before & 0xf0) | (value as u8)
                };
                let offset = state.caret;
                if let Err(error) = document.apply_edit(offset, before, after) {
                    set_status(&state, &format!("Edit failed: {error}"));
                    return true;
                }
                // Release the document lock before touching helpers that lock it again.
                // `std::sync::Mutex` is not re-entrant, so keeping this guard alive across
                // `update_edit_actions` deadlocks the GTK main thread on the next keystroke.
                drop(document);
                state.selection_anchor = None;
                state.nibble_high = !state.nibble_high;
                if state.nibble_high {
                    state.caret = state.caret.saturating_add(1).min(file_len - 1);
                }
                AppState::after_document_change(&mut state, file_len, file_len, None);
                set_status(
                    &state,
                    &format!(
                        "Edited 0x{offset:X}; {} nibble",
                        if state.nibble_high { "high" } else { "low" }
                    ),
                );
                drop(state);
                widget.queue_draw();
                app.refresh_inspector();
                return true;
            }
        }
    }

    // Navigation (supports Shift to extend selection).
    let nav = matches!(
        key,
        Key::Up
            | Key::Down
            | Key::Left
            | Key::Right
            | Key::Page_Up
            | Key::Page_Down
            | Key::Home
            | Key::End
    );
    if nav {
        if shift {
            if state.selection_anchor.is_none() {
                state.selection_anchor = Some(state.caret);
            }
        } else {
            state.selection_anchor = None;
        }
    }

    match key {
        Key::Up => {
            let row = state.caret / BYTES_PER_ROW as u64;
            state.caret = row.saturating_sub(row_step) * BYTES_PER_ROW as u64 + byte_column;
        }
        Key::Down => {
            let row = state.caret / BYTES_PER_ROW as u64;
            state.caret =
                ((row + row_step) * BYTES_PER_ROW as u64 + byte_column).min(file_len - 1);
        }
        Key::Left => {
            if state.caret_pane == CaretPane::Ascii {
                state.caret = state.caret.saturating_sub(1);
            } else if !state.nibble_high {
                state.nibble_high = true;
            } else if state.caret > 0 {
                state.caret -= 1;
                state.nibble_high = false;
            }
        }
        Key::Right => {
            if state.caret_pane == CaretPane::Ascii {
                state.caret = state.caret.saturating_add(1).min(file_len - 1);
            } else if state.nibble_high {
                state.nibble_high = false;
            } else {
                state.caret = state.caret.saturating_add(1).min(file_len - 1);
                state.nibble_high = true;
            }
        }
        Key::Page_Up => {
            state.caret = state.caret.saturating_sub(page_size * BYTES_PER_ROW as u64)
        }
        Key::Page_Down => {
            state.caret = state
                .caret
                .saturating_add(page_size * BYTES_PER_ROW as u64)
                .min(file_len - 1)
        }
        Key::Home => {
            if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                state.caret = 0;
            } else {
                let row = state.caret / BYTES_PER_ROW as u64;
                state.caret = row * BYTES_PER_ROW as u64;
            }
            state.nibble_high = true;
        }
        Key::End => {
            if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                state.caret = file_len - 1;
            } else {
                let row = state.caret / BYTES_PER_ROW as u64;
                state.caret = ((row + 1) * BYTES_PER_ROW as u64 - 1).min(file_len - 1);
            }
            state.nibble_high = false;
        }
        _ => return false,
    }
    let row = state.caret / BYTES_PER_ROW as u64;
    if row < state.top_row {
        state.top_row = row;
    } else if row >= state.top_row.saturating_add(page_size) {
        state.top_row = row.saturating_sub(page_size.saturating_sub(1));
    }
    if let Some(adj) = &state.adjustment {
        adj.set_value(state.top_row as f64);
    }
    let sel = selection_range(&state);
    let status = match sel {
        Some((a, b)) if a != b => format!(
            "Offset 0x{:X} ({}) — selection 0x{:X}..0x{:X} ({} bytes)",
            state.caret, state.caret, a, b, b - a + 1
        ),
        _ => format!("Offset 0x{:X} / {}", state.caret, state.caret),
    };
    set_status(&state, &status);
    drop(state);
    widget.queue_draw();
    app.refresh_inspector();
    true
}

#[cfg(test)]
mod m4_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn inspector_text_shows_values() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("hexforge-inspector-{nanos}.bin"));
        std::fs::write(&path, [0x41u8, 0x42, 0x43, 0x44, 0x00, 0xFF, 0x7F, 0x80]).unwrap();
        let doc = EditableDocument::open(&path).unwrap();
        let doc = Arc::new(Mutex::new(doc));
        let text = inspector_text(Some(&doc), 0, 8);
        assert!(text.contains("Offset:  0x0 (0)"));
        assert!(text.contains("Byte:    0x41   65  01000001"));
        assert!(text.contains("ASCII:   'A'"));
        assert!(text.contains("u16 LE:  16961 (0x4241)"));
        assert!(text.contains("u16 BE:  16706 (0x4142)"));
        assert_eq!(inspector_text(None, 0, 0), "No file open");
        assert_eq!(
            inspector_text(Some(&doc), 0, 0),
            "Empty file (0 bytes)",
            "an open empty file is distinct from no file"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn bookmarks_text_marks_current_and_empty() {
        let hint = "Ctrl+B toggle, F2/Shift+F2 next/prev.";
        let empty = bookmarks_text(&[], 0, hint);
        assert!(empty.contains("No bookmarks"));
        let text = bookmarks_text(&[0x10, 0x20, 0x30], 0x20, hint);
        assert!(text.contains(">  2. 0x20 (32)"));
        assert!(text.contains("   1. 0x10 (16)"));
        assert!(text.contains("Ctrl+B toggle"));
        let custom = bookmarks_text(&[], 0, "Ctrl+X toggle, F5/F6 next/prev.");
        assert!(custom.contains("Ctrl+X toggle"));
    }

    #[test]
    fn sidebar_width_shrinks_before_grid() {
        // Preferred width kept while the hex pane stays above its floor.
        assert_eq!(desired_sidebar_width(1180, 5, 300), 300);
        assert_eq!(desired_sidebar_width(1100, 5, 300), 300);
        // Narrower allocation: sidebar gives up space, hex pane pinned at floor.
        assert_eq!(desired_sidebar_width(900, 5, 300), 215);
        assert_eq!(900 - 5 - desired_sidebar_width(900, 5, 300), GRID_PREFERRED_MIN_WIDTH);
        // Sidebar bottoms out at its minimum; only then does the hex pane shrink.
        assert_eq!(desired_sidebar_width(800, 5, 300), SIDEBAR_MIN_WIDTH);
        assert_eq!(desired_sidebar_width(600, 5, 300), SIDEBAR_MIN_WIDTH);
        // A user-widened sidebar still gives up space first...
        assert_eq!(desired_sidebar_width(1000, 5, 500), 315);
        // ...and a user-narrowed one is preserved.
        assert_eq!(desired_sidebar_width(1000, 5, 180), 180);
        assert_eq!(
            sidebar_position_for_width(1180, 5, SIDEBAR_DEFAULT_WIDTH),
            875
        );
    }

    #[test]
    fn search_result_navigation_state() {
        let state = AppState::new();
        {
            let mut st = state.inner.borrow_mut();
            st.search_results = vec![0x10, 0x20, 0x30];
            st.search_results_query = Some("aa bb".to_string());
            st.search_result_index = 0;
        }
        assert!(state.has_search_results_for("aa bb"));
        assert!(state.has_search_results_for("  aa bb  "));
        assert!(!state.has_search_results_for("aa bc"));
        assert!(!AppState::new().has_search_results_for("aa bb"));
    }
}

#[cfg(test)]
mod recents_tests {
    use super::*;

    #[test]
    fn remember_recent_is_mru_first_deduped_and_capped() {
        let mut settings = AppSettings::default();
        let a = PathBuf::from("/tmp/a.bin");
        let b = PathBuf::from("/tmp/b.bin");
        settings.remember_recent(a.clone());
        settings.remember_recent(b.clone());
        settings.remember_recent(a.clone());
        assert_eq!(settings.recent_files, vec![a.clone(), b]);

        for i in 0..20 {
            settings.remember_recent(PathBuf::from(format!("/tmp/r{i}.bin")));
        }
        assert_eq!(settings.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(settings.recent_files[0], PathBuf::from("/tmp/r19.bin"));
        assert_eq!(
            settings.recent_files[MAX_RECENT_FILES - 1],
            PathBuf::from("/tmp/r10.bin")
        );
    }

    #[test]
    fn recents_round_trip_through_settings_text() {
        let mut settings = AppSettings::default();
        // ',' and '=' in a path must survive: entries are repeated lines,
        // and only the first '=' in a line separates key from value.
        settings.remember_recent(PathBuf::from("/tmp/plain.bin"));
        settings.remember_recent(PathBuf::from("/tmp/with,comma=equals.bin"));
        let parsed = AppSettings::from_text(&settings.to_text());
        assert_eq!(parsed.recent_files, settings.recent_files);
        assert_eq!(parsed.theme, settings.theme);
    }

    #[test]
    fn parse_settings_without_recents_and_with_duplicates() {
        let legacy = AppSettings::from_text("theme=light\nwindow_width=900\n");
        assert!(legacy.recent_files.is_empty());
        assert_eq!(legacy.window_width, 900);

        let mut text = String::new();
        text.push_str("recent_file=/tmp/a.bin\nrecent_file=/tmp/b.bin\nrecent_file=/tmp/a.bin\n");
        for i in 0..20 {
            text.push_str(&format!("recent_file=/tmp/x{i}.bin\n"));
        }
        let parsed = AppSettings::from_text(&text);
        assert_eq!(parsed.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(parsed.recent_files[0], PathBuf::from("/tmp/a.bin"));
        assert_eq!(parsed.recent_files[1], PathBuf::from("/tmp/b.bin"));
    }

    #[test]
    fn existing_recent_files_drops_missing_paths() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let existing = std::env::temp_dir().join(format!("hexforge-recent-{nanos}.bin"));
        std::fs::write(&existing, b"x").unwrap();

        let mut settings = AppSettings::default();
        settings.remember_recent(std::env::temp_dir().join("hexforge-no-such-file.bin"));
        settings.remember_recent(existing.clone());
        assert_eq!(settings.existing_recent_files(), vec![existing.clone()]);

        settings.forget_recent(&existing);
        assert!(settings.existing_recent_files().is_empty());
        std::fs::remove_file(&existing).ok();
    }
}

#[cfg(test)]
mod keybinding_tests {
    use super::*;

    fn shortcut(text: &str) -> Shortcut {
        Shortcut::parse(text).unwrap_or_else(|| panic!("failed to parse shortcut {text:?}"))
    }

    #[test]
    fn shortcuts_parse_and_format_canonical_text() {
        for (input, expected) in [
            ("Ctrl+O", "Ctrl+O"),
            ("ctrl+shift+s", "Ctrl+Shift+S"),
            ("SHIFT+F3", "Shift+F3"),
            ("Delete", "Delete"),
            ("Backspace", "Backspace"),
            ("Escape", "Escape"),
            (";", ";"),
            ("Ctrl+,", "Ctrl+,"),
            ("Ctrl+Plus", "Ctrl+Plus"),
            ("Alt+X", "Alt+X"),
            ("Super+K", "Super+K"),
        ] {
            assert_eq!(shortcut(input).format(), expected, "input {input:?}");
        }
        assert_eq!(shortcut("Ctrl+Shift+S").to_gtk_accel(), "<Primary><Shift>s");
        assert_eq!(shortcut("Ctrl+,").to_gtk_accel(), "<Primary>comma");
        assert_eq!(shortcut(";").to_gtk_accel(), "semicolon");
        assert_eq!(shortcut("Delete").to_gtk_accel(), "Delete");
        assert_eq!(shortcut("Ctrl+Plus").to_gtk_accel(), "<Primary>plus");
        assert!(Shortcut::parse("").is_none());
        assert!(Shortcut::parse("Ctrl+").is_none());
        assert!(Shortcut::parse("Hyper+X").is_none());
        assert!(Shortcut::parse("Ctrl").is_none());
        assert!(Shortcut::parse("Control_L").is_none());
    }

    #[test]
    fn event_normalization_matches_letters_and_modifiers() {
        use gtk::gdk::ModifierType as M;
        let ctrl_z = shortcut("Ctrl+Z");
        assert_eq!(
            Shortcut::from_event(Key::z, M::CONTROL_MASK),
            ctrl_z
        );
        // Keyval case follows Shift; matching still normalizes to Ctrl+Z.
        assert_eq!(
            Shortcut::from_event(Key::Z, M::CONTROL_MASK),
            ctrl_z
        );
        let ctrl_shift_x = shortcut("Ctrl+Shift+X");
        assert_eq!(
            Shortcut::from_event(Key::X, M::CONTROL_MASK | M::SHIFT_MASK),
            ctrl_shift_x
        );
        assert_ne!(
            Shortcut::from_event(Key::x, M::CONTROL_MASK | M::SHIFT_MASK),
            ctrl_z
        );
        assert_eq!(
            Shortcut::from_event(Key::semicolon, M::empty()),
            shortcut(";")
        );
        assert_eq!(
            Shortcut::from_event(Key::F3, M::SHIFT_MASK),
            shortcut("Shift+F3")
        );
    }

    #[test]
    fn shortcut_overrides_persist_and_resolve() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.shortcut_label(ShortcutAction::Open), "Ctrl+O");
        assert_eq!(
            defaults.shortcut_label(ShortcutAction::ToggleDisasm),
            "Unassigned"
        );

        let mut settings = AppSettings::default();
        settings.set_shortcut(ShortcutAction::Copy, Some(shortcut("Ctrl+X")));
        settings.set_shortcut(ShortcutAction::Redo, None);
        settings.set_shortcut(ShortcutAction::ToggleDisasm, Some(shortcut("Ctrl+D")));
        let text = settings.to_text();
        assert!(text.contains("keybinding.copy=Ctrl+X\n"));
        assert!(text.contains("keybinding.redo=None\n"));
        assert!(text.contains("keybinding.toggle-disasm=Ctrl+D\n"));

        let parsed = AppSettings::from_text(&text);
        assert_eq!(parsed, settings);
        assert_eq!(parsed.shortcut(ShortcutAction::Copy), Some(shortcut("Ctrl+X")));
        assert_eq!(parsed.shortcut(ShortcutAction::Redo), None);
        assert_eq!(
            parsed.shortcut(ShortcutAction::RedoAlt),
            Some(shortcut("Ctrl+Shift+Z"))
        );

        // Invalid or unknown overrides are ignored and fall back to defaults.
        let invalid = AppSettings::from_text(
            "keybinding.open=Hyper+Q\nkeybinding.nope=Ctrl+X\nkeybinding.?=Ctrl+Y\n",
        );
        assert_eq!(invalid.shortcut(ShortcutAction::Open), Some(shortcut("Ctrl+O")));
        assert!(invalid.keybindings.is_empty());

        let explicit_none = AppSettings::from_text("keybinding.open=None\n");
        assert_eq!(explicit_none.shortcut(ShortcutAction::Open), None);
        assert_eq!(explicit_none.shortcut_label(ShortcutAction::Open), "Unassigned");
    }

    #[test]
    fn conflict_and_action_lookup_follow_overrides() {
        let mut settings = AppSettings::default();
        assert_eq!(
            settings.shortcut_conflict(ShortcutAction::Open, shortcut("Ctrl+S")),
            Some(ShortcutAction::Save)
        );
        assert_eq!(
            settings.shortcut_conflict(ShortcutAction::Open, shortcut("Ctrl+X")),
            None
        );
        assert_eq!(
            settings.shortcut_action_for(shortcut("Ctrl+S")),
            Some(ShortcutAction::Save)
        );

        settings.set_shortcut(ShortcutAction::Copy, Some(shortcut("Ctrl+X")));
        assert_eq!(
            settings.shortcut_action_for(shortcut("Ctrl+X")),
            Some(ShortcutAction::Copy)
        );
        assert_eq!(settings.shortcut_action_for(shortcut("Ctrl+C")), None);
        assert_eq!(
            settings.shortcut_conflict(ShortcutAction::Save, shortcut("Ctrl+X")),
            Some(ShortcutAction::Copy)
        );
    }

    #[test]
    fn window_accels_follow_overrides_and_multiple_bindings() {
        let mut settings = AppSettings::default();
        assert_eq!(
            window_accels_for_action(&settings, "win.open"),
            vec!["<Primary>o"]
        );
        assert_eq!(
            window_accels_for_action(&settings, "win.redo"),
            vec!["<Primary>y", "<Primary><Shift>z"]
        );
        assert_eq!(
            window_accels_for_action(&settings, "win.settings"),
            vec!["<Primary>comma"]
        );
        assert!(window_accels_for_action(&settings, "win.toggle-disasm").is_empty());

        settings.set_shortcut(ShortcutAction::Open, Some(shortcut("Ctrl+P")));
        settings.set_shortcut(ShortcutAction::ToggleDisasm, Some(shortcut("Ctrl+D")));
        settings.set_shortcut(ShortcutAction::Redo, None);
        assert_eq!(
            window_accels_for_action(&settings, "win.open"),
            vec!["<Primary>p"]
        );
        assert_eq!(
            window_accels_for_action(&settings, "win.toggle-disasm"),
            vec!["<Primary>d"]
        );
        assert_eq!(
            window_accels_for_action(&settings, "win.redo"),
            vec!["<Primary><Shift>z"]
        );
        settings.set_shortcut(ShortcutAction::RedoAlt, Some(shortcut("Ctrl+R")));
        assert_eq!(
            window_accels_for_action(&settings, "win.redo"),
            vec!["<Primary>r"]
        );
    }
}

#[cfg(test)]
mod disasm_tests {
    use super::*;

    #[test]
    fn disasm_line_formats_offsets_bytes_and_invalid() {
        let insts = hexdisasm::disassemble(
            &[0x90, 0xEB, 0x02, 0xFF],
            0x1000,
            Bitness::Bits64,
            Syntax::Nasm,
        );
        let lines: Vec<DisasmLine> = insts.iter().map(disasm_line).collect();
        assert_eq!(lines[0].offset, 0x1000);
        assert_eq!(lines[0].len, 1);
        assert!(lines[0].text.contains("00001000"));
        assert!(lines[0].text.contains("90"));
        assert!(lines[0].text.contains("nop"));
        assert_eq!(lines[1].offset, 0x1001);
        assert_eq!(lines[1].flow, FlowControl::Branch);
        assert_eq!(lines[1].target, Some(0x1005));
        let bad = lines.iter().find(|l| l.offset == 0x1003).unwrap();
        assert_eq!(bad.len, 1);
        assert!(bad.text.contains("FF"));
        assert!(bad.text.contains("(bad)"));
    }

    #[test]
    fn disasm_line_index_maps_offsets_to_instructions() {
        let insts = hexdisasm::disassemble(
            &[0x48, 0x31, 0xC0, 0x90],
            0,
            Bitness::Bits64,
            Syntax::Nasm,
        );
        let lines: Vec<DisasmLine> = insts.iter().map(disasm_line).collect();
        assert_eq!(disasm_line_index(&lines, 0), Some(0));
        assert_eq!(disasm_line_index(&lines, 2), Some(0));
        assert_eq!(disasm_line_index(&lines, 3), Some(1));
        assert_eq!(disasm_line_index(&lines, 99), Some(1));
        assert_eq!(disasm_line_index(&[], 0), None);
    }
}

#[cfg(test)]
mod ui_regressions {
    use super::*;
    use gtk::glib::translate::IntoGlib;

    fn pump_main_context_for(ms: u64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < deadline {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        while glib::MainContext::default().iteration(false) {}
    }

    fn pump_until(timeout_ms: u64, condition: &dyn Fn() -> bool) -> bool {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            while glib::MainContext::default().iteration(false) {}
            if condition() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Depth-first search for a widget by its tooltip (used to poke the
    /// disassembly selector combos from the real main-window tree).
    fn find_widget_by_tooltip(root: &Widget, tooltip: &str) -> Option<Widget> {
        if root.tooltip_text().as_deref() == Some(tooltip) {
            return Some(root.clone());
        }
        let mut child = root.first_child();
        while let Some(widget) = child {
            if let Some(found) = find_widget_by_tooltip(&widget, tooltip) {
                return Some(found);
            }
            child = widget.next_sibling();
        }
        None
    }

    // Regression coverage for the two GTK re-entrancy crashes on the key path and
    // for the selection highlight's vertical position.
    // Kept as a single test because GTK can only be initialized once per process
    // and libtest gives every test its own thread. Needs a display (run under
    // Xvfb in CI); skips cleanly when none is available.
    #[test]
    fn keys_and_selection_band() {
        if gtk::init().is_err() {
            eprintln!("skipping: GTK display unavailable");
            return;
        }
        let path = std::env::temp_dir().join(format!(
            "hexforge-key-{}.bin",
            std::process::id()
        ));
        let mut data = vec![0u8; 64];
        data[0] = 0x61;
        std::fs::write(&path, data).unwrap();
        // Isolate settings.conf: open_path now persists recents there, and
        // this test must not write into the developer's real config.
        let config_dir =
            std::env::temp_dir().join(format!("hexforge-config-{}", std::process::id()));
        std::fs::create_dir_all(&config_dir).unwrap();
        let previous_config_home = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &config_dir);
        let state = AppState::new();
        let grid = HexGrid::new(state.clone());
        let adjustment = gtk::Adjustment::new(0.0, 0.0, 1.0, 1.0, 16.0, 1.0);
        connect_scroll_adjustment(&state, &adjustment, &grid);
        {
            let mut st = state.inner.borrow_mut();
            st.adjustment = Some(adjustment.clone());
            st.visible_rows = 1; // simulate a 1-row viewport so goto must scroll
        }
        state.open_path(path.clone(), &grid).unwrap();
        state.inner.borrow_mut().visible_rows = 1; // open_path keeps visible_rows; be explicit

        // 0. View mode blocks edits (feature: edit/view mode lock).
        state.inner.borrow_mut().edit_mode = false;
        let handled_locked = handle_key(&state, &grid.widget, gdk::Key::b, gdk::ModifierType::empty());
        assert!(handled_locked, "locked key should be consumed with status");
        let byte_locked = state
            .inner
            .borrow()
            .document
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .read_byte(0)
            .unwrap();
        assert_eq!(byte_locked, 0x61, "view mode must not modify bytes");

        // 1. Pressing a hex digit must not deadlock on the document mutex.
        state.inner.borrow_mut().edit_mode = true;
        let handled = handle_key(&state, &grid.widget, gdk::Key::a, gdk::ModifierType::empty());
        assert!(handled, "hex digit key should be handled");
        let byte = state
            .inner
            .borrow()
            .document
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .read_byte(0)
            .unwrap();
        assert_eq!(byte, 0xA1, "high nibble of 0x61 becomes 0xA1");

        // 2. Revealing a lower row calls `set_value` while `inner` is borrowed;
        //    the handler must not re-borrow (that panicked and aborted the app).
        state.goto(20, &grid);
        assert_eq!(state.inner.borrow().caret, 20);
        assert_eq!(state.inner.borrow().top_row, 1);

        // 3. A real scrollbar drag (no borrow held) must still update `top_row`.
        adjustment.set_value(3.0);
        assert_eq!(state.inner.borrow().top_row, 3);

        // 3b. Mouse/page scroll moves by a viewport page, not by a single row.
        {
            let mut st = state.inner.borrow_mut();
            st.visible_rows = 2;
            st.top_row = 0;
        }
        state.scroll_pages(1.0, &grid); // down
        assert_eq!(
            state.inner.borrow().top_row,
            2,
            "wheel down should move one page (2 rows)"
        );
        state.scroll_pages(1.0, &grid); // down again, clamped
        assert_eq!(
            state.inner.borrow().top_row,
            2,
            "wheel down should clamp at end"
        );
        state.scroll_pages(-1.0, &grid); // up
        assert_eq!(
            state.inner.borrow().top_row,
            0,
            "wheel up should move one page back"
        );

        // 4. The blue selection band must land on the row that holds the glyphs,
        //    not one row above it. Render the widget offscreen and look for the
        //    selection colour in the first hex column.
        {
            let mut state = state.inner.borrow_mut();
            state.top_row = 0;
            state.caret = 0;
            state.nibble_high = true;
            // Pin the known Light palette so a user's saved theme cannot
            // change the colours this geometry assertion looks for.
            state.theme = crate::theme::builtin_theme("light").unwrap();
        }
        grid.queue_draw();
        let window = gtk::Window::new();
        window.set_default_size(1000, 480);
        window.set_child(Some(&grid.widget));
        window.present();
        for _ in 0..20 {
            while glib::MainContext::default().iteration(false) {}
        }
        let (w, h) = (grid.widget.width(), grid.widget.height());
        assert!(w > 0 && h > 0, "grid must be allocated before snapshotting");
        let snapshot = gtk::Snapshot::new();
        window.snapshot_child(&grid.widget, &snapshot);
        let node = snapshot.to_node().expect("render node");
        let mut surface =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, w, h).unwrap();
        node.draw(&gtk::cairo::Context::new(&surface).unwrap());
        surface.flush();
        let (stride, width, height) = (
            surface.stride() as usize,
            surface.width() as usize,
            surface.height() as usize,
        );
        let data = surface.data().unwrap();
        let metrics = grid_metrics(&grid.widget);
        let x0 = (LEFT_PAD + GUTTER_WIDTH) as usize;
        let x1 = (x0 + metrics.char_width().floor() as usize).max(x0 + 1).min(width);
        let blue_rows: Vec<usize> = (0..height)
            .filter(|&y| {
                (x0..x1).any(|x| {
                    let i = y * stride + x * 4;
                    let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
                    b - r > 40 && b - g > 20
                })
            })
            .collect();
        let row_top = TOP_PAD + ROW_HEIGHT * 2.0;
        assert!(
            blue_rows.len() >= 10,
            "selection band not rendered: {blue_rows:?}"
        );
        assert!(
            blue_rows
                .iter()
                .all(|&y| y as f32 >= row_top && (y as f32) < row_top + ROW_HEIGHT),
            "selection band must stay on the selected row: {blue_rows:?}"
        );

        // 5. Sidebar paned: the divider is draggable and, when the window
        //    narrows, the sidebar gives up width before the hex pane does.
        {
            let start = GtkBox::new(Orientation::Horizontal, 0);
            start.set_size_request(200, -1);
            let end = GtkBox::new(Orientation::Horizontal, 0);
            end.set_size_request(SIDEBAR_MIN_WIDTH, -1);
            let (paned, sidebar_state) = make_sidebar_paned(
                &start.clone().upcast::<Widget>(),
                &end.clone().upcast::<Widget>(),
                695,
            );
            assert!(paned.resizes_start_child());
            assert!(!paned.resizes_end_child());
            assert!(!paned.shrinks_start_child());
            assert!(!paned.shrinks_end_child());
            assert!(paned.is_wide_handle());
            let paned_window = gtk::Window::new();
            paned_window.set_default_size(1000, 200);
            paned_window.set_child(Some(&paned));
            paned_window.present();
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                while glib::MainContext::default().iteration(false) {}
            }
            assert!(
                (290..=310).contains(&end.width()),
                "initial sidebar width {}",
                end.width()
            );
            assert!(
                (685..=705).contains(&start.width()),
                "initial hex pane width {}",
                start.width()
            );

            // Narrow the allocation: sidebar shrinks first, hex pane is
            // held near its preferred floor instead of dropping by all 200.
            paned.allocate(800, 200, -1, None);
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                while glib::MainContext::default().iteration(false) {}
            }
            assert!(
                end.width() <= 160,
                "sidebar must shrink first, got {} (hex {})",
                end.width(),
                start.width()
            );
            assert!(
                start.width() >= 620,
                "hex pane must be preserved, got {} (sidebar {})",
                start.width(),
                end.width()
            );

            // Dragging the divider (position change at constant width)
            // updates the preferred sidebar width.
            paned.set_position(400);
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                while glib::MainContext::default().iteration(false) {}
            }
            let preferred = sidebar_state.borrow().preferred_width;
            assert!(
                (385..=405).contains(&preferred),
                "drag must update preferred sidebar width, got {preferred}"
            );
            assert!(
                (380..=410).contains(&end.width()),
                "dragged sidebar width {}",
                end.width()
            );

            // Growing the window again keeps the dragged sidebar width and
            // gives the extra space to the hex pane.
            paned.allocate(1100, 200, -1, None);
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                while glib::MainContext::default().iteration(false) {}
            }
            assert!(
                (380..=410).contains(&end.width()),
                "grown sidebar width {}",
                end.width()
            );
            assert!(
                (680..=720).contains(&start.width()),
                "grown hex pane width {}",
                start.width()
            );

            // A drastic narrowing bottoms the sidebar out at its minimum.
            paned.allocate(600, 200, -1, None);
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                while glib::MainContext::default().iteration(false) {}
            }
            assert!(
                end.width() <= 160,
                "sidebar must bottom out at its minimum, got {} (hex {})",
                end.width(),
                start.width()
            );
            assert!(
                start.width() >= 430,
                "hex pane after drastic narrowing {}",
                start.width()
            );
            paned_window.destroy();
        }

        // 6. Recents: successful opens are recorded MRU-first (deduped),
        // persisted to settings.conf, and shown in the File -> Recents
        // submenu with the path as the win.open-recent target.
        {
            let second_path = std::env::temp_dir().join(format!(
                "hexforge-key-second-{}.bin",
                std::process::id()
            ));
            std::fs::write(&second_path, b"second").unwrap();
            state.open_path(second_path.clone(), &grid).unwrap();
            state.open_path(path.clone(), &grid).unwrap();

            let first = std::fs::canonicalize(&path).unwrap();
            let second = std::fs::canonicalize(&second_path).unwrap();
            assert_eq!(
                state.inner.borrow().settings.recent_files,
                vec![first.clone(), second.clone()],
                "reopening the first file must move it back to the front"
            );
            let persisted =
                std::fs::read_to_string(config_dir.join("hexforge").join("settings.conf"))
                    .unwrap();
            assert!(persisted.contains(&format!("recent_file={}", first.display())));
            assert!(persisted.contains(&format!("recent_file={}", second.display())));

            let recents_menu = gio::Menu::new();
            state.inner.borrow_mut().recents_menu = Some(recents_menu.clone());
            state.rebuild_recents_menu();
            assert_eq!(recents_menu.n_items(), 2);
            let label = |menu: &gio::Menu, i: i32| {
                menu.item_attribute_value(i, "label", None)
                    .and_then(|v| v.get::<String>())
            };
            let target = |menu: &gio::Menu, i: i32| {
                menu.item_attribute_value(i, "target", None)
                    .and_then(|v| v.get::<String>())
            };
            assert_eq!(label(&recents_menu, 0).unwrap(), first.display().to_string());
            assert_eq!(target(&recents_menu, 0).unwrap(), first.display().to_string());
            assert_eq!(label(&recents_menu, 1).unwrap(), second.display().to_string());

            // A file deleted after being recorded drops out of the menu.
            std::fs::remove_file(&second_path).unwrap();
            state.rebuild_recents_menu();
            assert_eq!(recents_menu.n_items(), 1);
            assert_eq!(label(&recents_menu, 0).unwrap(), first.display().to_string());

            // Clicking a Recents entry activates win.open-recent with the
            // path as target. Build the real main window (its menu bar
            // owns the live recents submenu) and activate the action the
            // way the popover menu does.
            std::fs::write(&second_path, b"second").unwrap();
            let app_window = gtk::ApplicationWindow::builder().build();
            let root = build_main_window_with_path(&app_window, state.clone(), None);
            app_window.set_child(Some(&root));
            app_window.present();
            for _ in 0..20 {
                while glib::MainContext::default().iteration(false) {}
            }
            let live_menu = state.inner.borrow().recents_menu.clone().unwrap();
            assert_eq!(live_menu.n_items(), 2);
            assert_eq!(label(&live_menu, 0).unwrap(), first.display().to_string());
            assert_eq!(label(&live_menu, 1).unwrap(), second.display().to_string());

            let action = app_window.lookup_action("open-recent").unwrap();
            let target = second.display().to_string();
            action.activate(Some(&glib::Variant::from(target.as_str())));
            assert_eq!(state.inner.borrow().path, Some(second_path.clone()));
            assert_eq!(label(&live_menu, 0).unwrap(), second.display().to_string());
            assert_eq!(
                state
                    .inner
                    .borrow()
                    .settings
                    .recent_files
                    .first()
                    .cloned(),
                Some(second.clone())
            );
            app_window.destroy();
            std::fs::remove_file(&second_path).ok();
        }

        // 7. Size-changing editing: insert, prefix paste, overflow setting,
        //    Backspace zero-fill, Delete shrink, undo/redo and empty files.
        {
            let mut st = state.inner.borrow_mut();
            // The recents test above built a real window whose scrollbar
            // replaced `state.adjustment`; re-point it at this test's own
            // adjustment so the size-editing assertions below observe it.
            st.adjustment = Some(adjustment.clone());
            st.edit_mode = true;
            st.visible_rows = 2;
            st.settings.paste_overflow_warning = true;
            st.settings.paste_overflow_insert_after = true;
        }
        let mut fixture = std::fs::read(&path).unwrap();
        fixture[10] = 0xAB; // sentinel for shift checks
        std::fs::write(&path, &fixture).unwrap();
        state.open_path(path.clone(), &grid).unwrap();
        let read_current = |app: &AppState| -> Vec<u8> {
            let (document, len) = {
                let st = app.inner.borrow();
                (st.document.clone().unwrap(), st.file_len)
            };
            let mut bytes = vec![0u8; len as usize];
            let doc = document.lock().unwrap();
            let n = doc.read_at(0, &mut bytes).unwrap();
            bytes.truncate(n);
            bytes
        };
        let assert_adjustment = |label: &str| {
            let (file_len, visible_rows, top_row, adjustment) = {
                let st = state.inner.borrow();
                (
                    st.file_len,
                    st.visible_rows,
                    st.top_row,
                    st.adjustment.clone().expect("adjustment must be set"),
                )
            };
            let expected_upper = row_count(file_len).max(1) as f64;
            let expected_page = (visible_rows.max(1) as f64).min(expected_upper);
            let expected_value = (top_row as f64).min((expected_upper - expected_page).max(0.0));
            let (lower, value, upper, page) = (
                adjustment.lower(),
                adjustment.value(),
                adjustment.upper(),
                adjustment.page_size(),
            );
            assert!(
                lower + page <= upper + 1e-6,
                "{label}: lower+page ({lower}+{page}) > upper ({upper})"
            );
            assert!(page >= 1.0, "{label}: page size must stay positive");
            assert!(
                (upper - expected_upper).abs() < 1e-6,
                "{label}: upper {upper} != expected {expected_upper}"
            );
            assert!(
                (page - expected_page).abs() < 1e-6,
                "{label}: page {page} != expected {expected_page}"
            );
            assert!(
                (value - expected_value).abs() < 1e-6,
                "{label}: value {value} != expected {expected_value}"
            );
        };
        assert_adjustment("reopened fixture");

        // No selection: paste inserts BEFORE the caret byte, shifting content
        // and bookmarks; structural edit invalidates search/plugin caches.
        {
            let mut st = state.inner.borrow_mut();
            st.caret = 2;
            st.selection_anchor = None;
            st.highlighter = Some(0);
            st.search_results = vec![0, 1];
            st.search_results_query = Some("aa".into());
            st.bookmarks = vec![3];
            st.plugin_annotations.insert(0, "stale".into());
        }
        state.paste_hex("AA BB CC", &grid).unwrap();
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 67, "insert grows the document");
            assert_eq!(st.caret, 4, "caret lands on last inserted byte");
            assert!(st.selection_anchor.is_none());
            assert!(st.search_results.is_empty());
            assert_eq!(st.search_results_query, None);
            assert_eq!(st.highlighter, None);
            assert!(st.plugin_annotations.is_empty());
            assert_eq!(st.bookmarks, vec![6], "bookmark shifts with insertion");
        }
        {
            let bytes = read_current(&state);
            assert_eq!(&bytes[2..5], &[0xAA, 0xBB, 0xCC]);
            assert_eq!(bytes[13], 0xAB, "sentinel shifted by insert");
        }
        assert_eq!(adjustment.upper(), row_count(67) as f64);
        assert_adjustment("after insert");
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::z,
            gdk::ModifierType::CONTROL_MASK
        ));
        assert_eq!(state.inner.borrow().file_len, 64);
        assert_eq!(read_current(&state)[13], 0, "undo restores shifted view");
        assert_eq!(read_current(&state)[10], 0xAB);
        assert_adjustment("after undo insert");

        // Selection + shorter clipboard: overwrite only the prefix, no resize,
        // no warning; clear selection and stop at last pasted byte.
        {
            let mut st = state.inner.borrow_mut();
            st.selection_anchor = Some(2);
            st.caret = 9; // selection 2..=9 (8 bytes)
        }
        state.paste_hex("DE AD BE EF", &grid).unwrap();
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 64, "short paste must not resize");
            assert_eq!(st.caret, 5, "caret at last pasted byte");
            assert!(st.selection_anchor.is_none());
        }
        {
            let bytes = read_current(&state);
            assert_eq!(&bytes[2..6], &[0xDE, 0xAD, 0xBE, 0xEF]);
            assert_eq!(&bytes[6..10], &[0, 0, 0, 0], "tail of selection untouched");
        }
        assert_adjustment("after short selection paste");
        assert!(state.undo(&grid).is_ok());
        assert_eq!(&read_current(&state)[2..6], &[0, 0, 0, 0]);

        // Warning enabled: a longer paste opens the modal choice dialog first.
        let pump_main_loop = || {
            for _ in 0..20 {
                while glib::MainContext::default().iteration(false) {}
            }
        };
        let find_new_dialog = |before: &[gtk::Widget]| -> gtk::MessageDialog {
            for _ in 0..20 {
                while glib::MainContext::default().iteration(false) {}
            }
            gtk::Window::list_toplevels()
                .into_iter()
                .filter(|w| !before.iter().any(|old| old == w))
                .find_map(|w| w.downcast::<gtk::MessageDialog>().ok())
                .expect("paste overflow warning dialog")
        };

        {
            let mut st = state.inner.borrow_mut();
            st.settings.paste_overflow_warning = true;
            st.selection_anchor = Some(2);
            st.caret = 5; // selection 2..=5 (4 bytes)
        }
        let before = gtk::Window::list_toplevels();
        state.paste_hex("11 22 33 44 55 66 77", &grid).unwrap();
        let dialog = find_new_dialog(&before);
        assert_eq!(
            dialog.text().as_deref(),
            Some("Clipboard is longer than the selection")
        );
        assert_eq!(
            state.inner.borrow().file_len,
            64,
            "dialog must defer the paste until answered"
        );
        // "Overwrite selection only" replaces the 4 selected bytes with the
        // clipboard prefix and discards the rest.
        let response_no = gtk::ResponseType::No.into_glib();
        dialog.emit_by_name::<()>("response", &[&response_no]);
        pump_main_loop();
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 64);
            assert_eq!(st.caret, 5);
            assert!(st.selection_anchor.is_none());
        }
        assert_eq!(&read_current(&state)[2..6], &[0x11, 0x22, 0x33, 0x44]);
        assert_eq!(read_current(&state)[6], 0);
        assert!(state.undo(&grid).is_ok());

        // The dialog is async: if the selection changed before it was
        // answered, the response must be revalidated and rejected.
        {
            let mut st = state.inner.borrow_mut();
            st.selection_anchor = Some(2);
            st.caret = 5;
        }
        let before = gtk::Window::list_toplevels();
        state.paste_hex("11 22 33 44 55 66 77", &grid).unwrap();
        let dialog = find_new_dialog(&before);
        {
            let mut st = state.inner.borrow_mut();
            st.selection_anchor = Some(0);
            st.caret = 1;
        }
        let response_yes = gtk::ResponseType::Yes.into_glib();
        dialog.emit_by_name::<()>("response", &[&response_yes]);
        pump_main_loop();
        assert_eq!(
            state.inner.borrow().file_len,
            64,
            "stale dialog response must not mutate the document"
        );
        assert_eq!(read_current(&state)[2], 0);

        // Default "insert overflow after" choice replaces selection with the
        // full clipboard, growing the file and shifting later bytes.
        {
            let mut st = state.inner.borrow_mut();
            st.selection_anchor = Some(2);
            st.caret = 5;
        }
        let before = gtk::Window::list_toplevels();
        state.paste_hex("11 22 33 44 55 66 77", &grid).unwrap();
        let dialog = find_new_dialog(&before);
        let response_yes = gtk::ResponseType::Yes.into_glib();
        dialog.emit_by_name::<()>("response", &[&response_yes]);
        pump_main_loop();
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 67);
            assert_eq!(st.caret, 8);
            assert!(st.selection_anchor.is_none());
        }
        {
            let bytes = read_current(&state);
            assert_eq!(&bytes[2..9], &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]);
            assert_eq!(bytes[13], 0xAB);
        }
        assert!(state.undo(&grid).is_ok());
        assert_eq!(state.inner.borrow().file_len, 64);

        // Selection + longer clipboard, warning disabled: configured default
        // controls whether overflow inserts after the selection or is discarded.
        {
            let mut st = state.inner.borrow_mut();
            st.settings.paste_overflow_warning = false;
            st.settings.paste_overflow_insert_after = true;
            st.selection_anchor = Some(2);
            st.caret = 5; // selection 2..=5 (4 bytes)
        }
        state.paste_hex("01 02 03 04 05 06 07", &grid).unwrap();
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 67, "overflow insert grows by 3");
            assert_eq!(st.caret, 8, "caret at end of inserted overflow");
            assert!(st.selection_anchor.is_none());
        }
        {
            let bytes = read_current(&state);
            assert_eq!(&bytes[2..9], &[1, 2, 3, 4, 5, 6, 7]);
            assert_eq!(bytes[13], 0xAB, "bytes after selection shifted by overflow");
        }
        assert_adjustment("after overflow insert");
        assert!(state.undo(&grid).is_ok());
        assert_eq!(state.inner.borrow().file_len, 64);

        {
            let mut st = state.inner.borrow_mut();
            st.settings.paste_overflow_insert_after = false;
            st.selection_anchor = Some(2);
            st.caret = 5;
        }
        state.paste_hex("0A 0B 0C 0D 0E 0F", &grid).unwrap();
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 64, "overwrite-selection-only does not resize");
            assert_eq!(st.caret, 5);
            assert!(st.selection_anchor.is_none());
        }
        {
            let bytes = read_current(&state);
            assert_eq!(&bytes[2..6], &[0x0A, 0x0B, 0x0C, 0x0D]);
            assert_eq!(bytes[6], 0, "bytes beyond selection untouched");
            assert_eq!(bytes[10], 0xAB);
        }
        assert!(state.undo(&grid).is_ok());

        // Backspace zeroes the selection without resizing; already-zero is a
        // no-op and undo restores the original byte.
        {
            let mut st = state.inner.borrow_mut();
            st.settings.paste_overflow_warning = true;
            st.settings.paste_overflow_insert_after = true;
            st.selection_anchor = Some(0);
            st.caret = 1;
        }
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::BackSpace,
            gdk::ModifierType::empty()
        ));
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 64);
            assert_eq!(st.caret, 0);
        }
        assert_eq!(read_current(&state)[0], 0x00);
        assert_eq!(read_current(&state)[1], 0x00);
        let depth_after_zero = state
            .inner
            .borrow()
            .document
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .undo_depth();
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::BackSpace,
            gdk::ModifierType::empty()
        ));
        let depth_after_noop = state
            .inner
            .borrow()
            .document
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .undo_depth();
        assert_eq!(depth_after_zero, depth_after_noop, "already-zero Backspace is a no-op");
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::z,
            gdk::ModifierType::CONTROL_MASK
        ));
        assert_eq!(read_current(&state)[0], 0x61);

        // Delete removes the selection and shrinks the file; content after the
        // selection shifts left and undo restores both length and bytes.
        {
            let mut st = state.inner.borrow_mut();
            st.selection_anchor = Some(0);
            st.caret = 1;
        }
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::Delete,
            gdk::ModifierType::empty()
        ));
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 62);
            assert_eq!(st.caret, 0);
            assert!(st.selection_anchor.is_none());
        }
        assert_eq!(read_current(&state)[8], 0xAB, "sentinel shifted left by delete");
        assert_adjustment("after delete");
        assert!(state.undo(&grid).is_ok());
        assert_eq!(state.inner.borrow().file_len, 64);
        assert_eq!(read_current(&state)[0], 0x61);
        assert_eq!(read_current(&state)[10], 0xAB);

        // Delete with no selection removes the byte at the caret and clamps.
        {
            let mut st = state.inner.borrow_mut();
            st.selection_anchor = None;
            st.caret = 63;
        }
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::Delete,
            gdk::ModifierType::empty()
        ));
        assert_eq!(state.inner.borrow().file_len, 63);
        assert_eq!(state.inner.borrow().caret, 62);
        assert!(state.undo(&grid).is_ok());
        assert_eq!(state.inner.borrow().file_len, 64);

        // Empty file: adjustment stays valid, Delete/Backspace are no-ops,
        // paste inserts at 0, deleting everything can be undone while empty,
        // and an empty file saves back as zero bytes.
        let empty_path = std::env::temp_dir().join(format!(
            "hexforge-key-empty-{}.bin",
            std::process::id()
        ));
        std::fs::write(&empty_path, []).unwrap();
        state.open_path(empty_path.clone(), &grid).unwrap();
        assert_eq!(state.inner.borrow().file_len, 0);
        assert_eq!(state.inner.borrow().caret, 0);
        assert_adjustment("empty file open");
        let empty_snapshot = gtk::Snapshot::new();
        window.snapshot_child(&grid.widget, &empty_snapshot);
        let _ = empty_snapshot.to_node();
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::Delete,
            gdk::ModifierType::empty()
        ));
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::BackSpace,
            gdk::ModifierType::empty()
        ));
        assert_eq!(state.inner.borrow().file_len, 0);
        state.paste_hex("A1 B2", &grid).unwrap();
        {
            let st = state.inner.borrow();
            assert_eq!(st.file_len, 2);
            assert_eq!(st.caret, 1);
            assert!(st.selection_anchor.is_none());
        }
        assert_eq!(read_current(&state), vec![0xA1, 0xB2]);
        assert_adjustment("pasted into empty file");
        {
            let mut st = state.inner.borrow_mut();
            st.selection_anchor = Some(0);
            st.caret = 1;
        }
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::Delete,
            gdk::ModifierType::empty()
        ));
        assert_eq!(state.inner.borrow().file_len, 0);
        assert_adjustment("deleted to empty");
        // Undo must still work when the document is empty.
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::z,
            gdk::ModifierType::CONTROL_MASK
        ));
        assert_eq!(state.inner.borrow().file_len, 2);
        assert_eq!(read_current(&state), vec![0xA1, 0xB2]);
        assert!(handle_key(
            &state,
            &grid.widget,
            gdk::Key::y,
            gdk::ModifierType::CONTROL_MASK
        ));
        assert_eq!(state.inner.borrow().file_len, 0);
        state.save(&grid).unwrap();
        assert!(std::fs::read(&empty_path).unwrap().is_empty());
        std::fs::remove_file(&empty_path).ok();

        // 7b. Rebinding shortcuts in Settings: overrides persist, conflicts
        //     are rejected, old keys stop firing, new chords work, and reset
        //     restores the defaults.
        {
            state.open_path(path.clone(), &grid).unwrap();
            state.inner.borrow_mut().edit_mode = true;
            // Conflicting bindings are rejected without touching settings.
            let conflict = state
                .set_shortcut_binding(
                    ShortcutAction::SelectAll,
                    Some(Shortcut::parse("Ctrl+Z").unwrap()),
                );
            assert!(conflict.is_err(), "Ctrl+Z is already Undo");
            assert_eq!(
                state.inner.borrow().settings.shortcut(ShortcutAction::SelectAll),
                Shortcut::parse("Ctrl+A")
            );

            // Rebind Select all from Ctrl+A to Ctrl+X (the requested example).
            state
                .set_shortcut_binding(
                    ShortcutAction::SelectAll,
                    Some(Shortcut::parse("Ctrl+X").unwrap()),
                )
                .unwrap();
            {
                let mut st = state.inner.borrow_mut();
                st.selection_anchor = None;
                st.caret = 0;
            }
            assert!(
                !handle_key(
                    &state,
                    &grid.widget,
                    gdk::Key::a,
                    gdk::ModifierType::CONTROL_MASK
                ),
                "old Ctrl+A binding must stop firing"
            );
            assert!(state.inner.borrow().selection_anchor.is_none());
            assert!(handle_key(
                &state,
                &grid.widget,
                gdk::Key::x,
                gdk::ModifierType::CONTROL_MASK
            ));
            {
                let st = state.inner.borrow();
                assert_eq!(st.selection_anchor, Some(0));
                assert_eq!(st.caret, st.file_len - 1);
            }
            let persisted =
                std::fs::read_to_string(config_dir.join("hexforge").join("settings.conf"))
                    .unwrap();
            assert!(persisted.contains("keybinding.select-all=Ctrl+X"));

            // Reset removes the override and restores Ctrl+A.
            state.reset_shortcut_binding(ShortcutAction::SelectAll);
            assert_eq!(
                state.inner.borrow().settings.shortcut(ShortcutAction::SelectAll),
                Shortcut::parse("Ctrl+A")
            );
            state.inner.borrow_mut().selection_anchor = None;
            assert!(!handle_key(
                &state,
                &grid.widget,
                gdk::Key::x,
                gdk::ModifierType::CONTROL_MASK
            ));
            assert!(handle_key(
                &state,
                &grid.widget,
                gdk::Key::a,
                gdk::ModifierType::CONTROL_MASK
            ));

            // Rebind an editing command to a chord and verify the old key is
            // no longer handled while the new chord shrinks the document.
            state
                .set_shortcut_binding(
                    ShortcutAction::Delete,
                    Some(Shortcut::parse("Ctrl+Shift+D").unwrap()),
                )
                .unwrap();
            {
                let mut st = state.inner.borrow_mut();
                st.selection_anchor = None;
                st.caret = 0;
            }
            let before_len = state.inner.borrow().file_len;
            assert!(!handle_key(
                &state,
                &grid.widget,
                gdk::Key::Delete,
                gdk::ModifierType::empty()
            ));
            assert_eq!(state.inner.borrow().file_len, before_len);
            assert!(handle_key(
                &state,
                &grid.widget,
                gdk::Key::d,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ));
            assert_eq!(state.inner.borrow().file_len, before_len - 1);
            state.undo(&grid).unwrap();
            state.reset_shortcut_binding(ShortcutAction::Delete);

            // Settings dialog builds with the editable keybinding rows.
            let settings_state = AppState::new();
            let settings_window = gtk::ApplicationWindow::builder().build();
            let settings_root =
                build_main_window_with_path(&settings_window, settings_state.clone(), None);
            settings_window.set_child(Some(&settings_root));
            settings_window.present();
            for _ in 0..20 {
                while glib::MainContext::default().iteration(false) {}
            }
            settings_window
                .lookup_action("settings")
                .expect("win.settings action")
                .activate(None);
            assert!(
                pump_until(1000, &|| {
                    gtk::Window::list_toplevels().iter().any(|w| {
                        w.downcast_ref::<gtk::Dialog>()
                            .is_some_and(|d| d.title().as_deref() == Some("Settings"))
                    })
                }),
                "settings dialog did not open"
            );
            for toplevel in gtk::Window::list_toplevels() {
                if toplevel
                    .downcast_ref::<gtk::Dialog>()
                    .is_some_and(|d| d.title().as_deref() == Some("Settings"))
                {
                    toplevel.downcast::<gtk::Dialog>().unwrap().response(ResponseType::Close);
                }
            }
            for _ in 0..5 {
                while glib::MainContext::default().iteration(false) {}
            }
            show_shortcut_capture_dialog(
                &settings_window,
                settings_state.clone(),
                ShortcutAction::Open,
                Rc::new(|| {}),
            );
            assert!(
                pump_until(1000, &|| {
                    gtk::Window::list_toplevels().iter().any(|w| {
                        w.downcast_ref::<gtk::Dialog>().is_some_and(|d| {
                            d.title().as_deref() == Some("Set Shortcut — Open file")
                        })
                    })
                }),
                "shortcut capture dialog did not open"
            );
            for toplevel in gtk::Window::list_toplevels() {
                if toplevel.downcast_ref::<gtk::Dialog>().is_some_and(|d| {
                    d.title().as_deref() == Some("Set Shortcut — Open file")
                }) {
                    toplevel
                        .downcast::<gtk::Dialog>()
                        .unwrap()
                        .response(ResponseType::Cancel);
                }
            }
            for _ in 0..5 {
                while glib::MainContext::default().iteration(false) {}
            }
            settings_window.destroy();
        }

        // 8. Disassembly pane: toggled via the View action, decodes live
        //    EditableDocument bytes off the main thread, stays aligned with
        //    hex scrolling, follows carets/clicks/branches, refreshes after
        //    edits without touching on-disk bytes, auto-detects ELF bitness,
        //    and honors syntax / manual bitness selectors.
        {
            let code_path = std::env::temp_dir().join(format!(
                "hexforge-disasm-{}.bin",
                std::process::id()
            ));
            let elf_path = std::env::temp_dir().join(format!(
                "hexforge-disasm-elf-{}.bin",
                std::process::id()
            ));
            let mut code = vec![0x90u8; 128];
            code[1..4].copy_from_slice(&[0x48, 0x31, 0xC0]); // xor rax,rax
            code[4..6].copy_from_slice(&[0xEB, 0x02]); // jmp +2 -> offset 8
            code[6] = 0xCC;
            code[7] = 0xCC;
            code[8] = 0xC3;
            std::fs::write(&code_path, &code).unwrap();

            let mut elf = vec![0x90u8; 64];
            elf[0..4].copy_from_slice(b"\x7fELF");
            elf[4] = 2; // ELFCLASS64
            elf[5] = 1; // little-endian
            elf[0x12..0x14].copy_from_slice(&0x3Eu16.to_le_bytes()); // EM_X86_64
            elf[0x18..0x20].copy_from_slice(&0x401000u64.to_le_bytes());
            std::fs::write(&elf_path, &elf).unwrap();

            let disasm_state = AppState::new();
            let disasm_window = gtk::ApplicationWindow::builder().build();
            disasm_window.set_default_size(1000, 640);
            let disasm_root = build_main_window_with_path(
                &disasm_window,
                disasm_state.clone(),
                Some(code_path.clone()),
            );
            disasm_window.set_child(Some(&disasm_root));
            disasm_window.present();
            for _ in 0..20 {
                while glib::MainContext::default().iteration(false) {}
            }

            let toggle = disasm_window
                .lookup_action("toggle-disasm")
                .expect("win.toggle-disasm action");
            toggle.activate(None);
            assert!(disasm_state.inner.borrow().disasm_enabled);
            assert!(
                pump_until(3000, &|| {
                    let st = disasm_state.inner.borrow();
                    !st.disasm_lines.is_empty()
                        && st
                            .disasm_label
                            .as_ref()
                            .is_some_and(|l| l.text().contains("instructions"))
                }),
                "disassembly decode did not finish"
            );
            {
                let st = disasm_state.inner.borrow();
                assert_eq!(st.disasm_lines[0].offset, 0);
                assert!(st.disasm_lines[0].text.contains("nop"));
                let xor = st.disasm_lines.iter().find(|l| l.offset == 1).unwrap();
                assert!(xor.text.contains("xor"));
                let jmp = st.disasm_lines.iter().find(|l| l.offset == 4).unwrap();
                assert!(jmp.text.contains("jmp"));
                assert_eq!(jmp.flow, FlowControl::Branch);
                assert_eq!(jmp.target, Some(8));
                let summary = st.disasm_label.as_ref().unwrap().text().to_string();
                assert!(summary.contains("x86-64"), "summary was {summary:?}");
            }

            // Clicking a disassembly line moves the hex caret; Enter/follow
            // jumps to a direct branch target.
            let jmp_index = {
                let st = disasm_state.inner.borrow();
                st.disasm_lines
                    .iter()
                    .position(|l| l.offset == 4)
                    .unwrap()
            };
            disasm_state.disasm_set_top(0);
            handle_disasm_click(
                &disasm_state,
                jmp_index as f32 * DISASM_LINE_HEIGHT + 4.0,
            );
            assert_eq!(disasm_state.inner.borrow().caret, 4);
            let lines_before_move = disasm_state.inner.borrow().disasm_lines.len();
            disasm_state.disasm_follow_target(jmp_index);
            assert_eq!(disasm_state.inner.borrow().caret, 8);
            assert_eq!(
                disasm_state.inner.borrow().disasm_lines.len(),
                lines_before_move,
                "moving within the same viewport window must keep cached lines"
            );

            // Current-instruction highlight geometry: render the disassembly
            // widget offscreen and check the careted line's highlight band
            // (and caret accent) contains the blue pixels and no other line
            // does.
            {
                let mut st = disasm_state.inner.borrow_mut();
                st.theme = crate::theme::builtin_theme("light").unwrap();
                st.caret = 8;
            }
            disasm_state.refresh_inspector();
            disasm_state.disasm_set_top(0);
            let highlight_index = {
                let st = disasm_state.inner.borrow();
                st.disasm_lines
                    .iter()
                    .position(|l| 8 >= l.offset && 8 < l.offset + l.len as u64)
                    .unwrap()
            };
            let ghost = disasm_imp::DisasmWidget::create(disasm_state.clone());
            let ghost_window = gtk::Window::new();
            ghost_window.set_default_size(520, 200);
            ghost_window.set_child(Some(&ghost));
            ghost_window.present();
            pump_main_context_for(80);
            let (gw, gh) = (ghost.width(), ghost.height());
            assert!(gw > 0 && gh > 0, "disasm widget must be allocated");
            let snap = gtk::Snapshot::new();
            ghost_window.snapshot_child(&ghost, &snap);
            let node = snap.to_node().expect("disasm render node");
            let mut surface =
                gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, gw, gh).unwrap();
            node.draw(&gtk::cairo::Context::new(&surface).unwrap());
            surface.flush();
            let (stride, width, height) = (
                surface.stride() as usize,
                surface.width() as usize,
                surface.height() as usize,
            );
            let data = surface.data().unwrap();
            let blue_rows: Vec<usize> = (0..height)
                .filter(|&y| {
                    (0..width).any(|x| {
                        let i = y * stride + x * 4;
                        let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
                        b - r > 40 && b - g > 20
                    })
                })
                .collect();
            let band_top = DISASM_LINE_HEIGHT * highlight_index as f32;
            let band_bottom = band_top + DISASM_LINE_HEIGHT;
            assert!(
                blue_rows.len() >= 10,
                "disassembly caret band not rendered: {blue_rows:?}"
            );
            assert!(
                blue_rows
                    .iter()
                    .all(|&y| (y as f32) >= band_top && (y as f32) < band_bottom),
                "disassembly caret band must stay on line {highlight_index}: {blue_rows:?}"
            );
            ghost_window.destroy();

            // Live bytes: editing byte 4 (jmp -> nop) in the document must
            // update the disassembly while the on-disk file stays untouched.
            {
                let document = disasm_state.inner.borrow().document.clone().unwrap();
                let mut doc = document.lock().unwrap();
                let before = doc.read_byte(4).unwrap();
                doc.apply_edit(4, before, 0x90).unwrap();
            }
            {
                let mut st = disasm_state.inner.borrow_mut();
                AppState::after_document_change(&mut st, 128, 128, None);
            }
            disasm_state.refresh_inspector();
            assert!(
                pump_until(3000, &|| {
                    let st = disasm_state.inner.borrow();
                    st.disasm_lines
                        .iter()
                        .find(|l| l.offset == 4)
                        .is_some_and(|l| l.text.contains("nop"))
                }),
                "edit did not refresh the disassembly"
            );
            assert_eq!(
                std::fs::read(&code_path).unwrap()[4],
                0xEB,
                "disassembly must decode live document bytes, not the disk file"
            );

            // Hex scroll sync: a scrollbar move updates top_row and decodes a
            // window starting at the new first visible hex row (32 = row 2).
            {
                let mut st = disasm_state.inner.borrow_mut();
                st.visible_rows = 2;
                configure_adjustment(&st);
            }
            let hex_adjustment = disasm_state.inner.borrow().adjustment.clone().unwrap();
            hex_adjustment.set_value(2.0);
            assert_eq!(disasm_state.inner.borrow().top_row, 2);
            assert!(
                pump_until(3000, &|| {
                    let st = disasm_state.inner.borrow();
                    st.disasm_lines
                        .first()
                        .is_some_and(|l| l.offset == 32)
                        && st.disasm_top_line == 0
                }),
                "disassembly did not follow hex scroll"
            );

            // ELF auto-detection selects x86-64 decode mode from the live bytes.
            let grid2 = HexGrid::new(disasm_state.clone());
            disasm_state.open_path(elf_path.clone(), &grid2).unwrap();
            assert!(
                pump_until(3000, &|| {
                    let st = disasm_state.inner.borrow();
                    !st.disasm_lines.is_empty()
                        && st
                            .disasm_label
                            .as_ref()
                            .is_some_and(|l| l.text().contains("auto ELF"))
                }),
                "ELF auto-detect summary missing"
            );
            {
                let st = disasm_state.inner.borrow();
                let summary = st.disasm_label.as_ref().unwrap().text().to_string();
                assert!(summary.contains("x86-64 (auto ELF)"), "{summary:?}");
            }

            // Syntax selector: Gas changes the rendered xor operands.
            disasm_state.open_path(code_path.clone(), &grid2).unwrap();
            assert!(
                pump_until(3000, &|| {
                    let st = disasm_state.inner.borrow();
                    st.disasm_lines
                        .iter()
                        .find(|l| l.offset == 1)
                        .is_some_and(|l| l.text.contains("xor"))
                        && st
                            .disasm_label
                            .as_ref()
                            .is_some_and(|l| l.text().contains("instructions"))
                }),
                "reopen did not decode"
            );
            let nasm_xor = disasm_state
                .inner
                .borrow()
                .disasm_lines
                .iter()
                .find(|l| l.offset == 1)
                .unwrap()
                .text
                .clone();
            let syntax_combo = find_widget_by_tooltip(&disasm_root, "Assembly syntax")
                .and_then(|w| w.downcast::<gtk::ComboBoxText>().ok())
                .expect("syntax selector");
            syntax_combo.set_active_id(Some("gas"));
            assert!(
                pump_until(3000, &|| {
                    let st = disasm_state.inner.borrow();
                    st.disasm_lines
                        .iter()
                        .find(|l| l.offset == 1)
                        .is_some_and(|l| l.text.contains('%') && l.text != nasm_xor)
                }),
                "Gas syntax did not re-render"
            );

            // Bitness override selector: manual 32-bit mode is reflected in
            // the summary, proving the combo drives the decode.
            let bitness_combo = find_widget_by_tooltip(&disasm_root, "Decode mode (Auto detects x86 ELF/PE)")
                .and_then(|w| w.downcast::<gtk::ComboBoxText>().ok())
                .expect("bitness selector");
            bitness_combo.set_active_id(Some("32"));
            assert!(
                pump_until(3000, &|| {
                    let st = disasm_state.inner.borrow();
                    !st.disasm_lines.is_empty()
                        && st
                            .disasm_label
                            .as_ref()
                            .is_some_and(|l| l.text().contains("x86-32 (manual)"))
                }),
                "manual bitness summary missing"
            );

            // Toggling the pane off clears its decoded lines; toggling it
            // back on decodes again.
            toggle.activate(None);
            {
                let st = disasm_state.inner.borrow();
                assert!(!st.disasm_enabled);
                assert!(st.disasm_lines.is_empty());
            }
            toggle.activate(None);
            assert!(disasm_state.inner.borrow().disasm_enabled);
            assert!(
                pump_until(3000, &|| {
                    !disasm_state.inner.borrow().disasm_lines.is_empty()
                }),
                "re-enabling the pane did not decode"
            );

            disasm_window.destroy();
            std::fs::remove_file(&code_path).ok();
            std::fs::remove_file(&elf_path).ok();
        }

        // 9. Assembling (Phase 3): edit the instruction at the caret through
        //    the "edit instruction" command/dialog, splice the assembled bytes
        //    (size-changing and undoable), refresh from live document bytes,
        //    and reject invalid input without touching the document.
        {
            let asm_path = std::env::temp_dir().join(format!(
                "hexforge-asm-{}.bin",
                std::process::id()
            ));
            let mut fixture = vec![0x90u8; 64];
            fixture[0..3].copy_from_slice(&[0x48, 0x89, 0xD8]); // mov rax, rbx
            fixture[4] = 0xC3; // ret
            std::fs::write(&asm_path, &fixture).unwrap();

            let asm_state = AppState::new();
            let asm_window = gtk::ApplicationWindow::builder().build();
            asm_window.set_default_size(1000, 640);
            let asm_root = build_main_window_with_path(
                &asm_window,
                asm_state.clone(),
                Some(asm_path.clone()),
            );
            asm_window.set_child(Some(&asm_root));
            asm_window.present();
            for _ in 0..20 {
                while glib::MainContext::default().iteration(false) {}
            }
            let asm_grid = HexGrid::new(asm_state.clone());
            {
                let mut st = asm_state.inner.borrow_mut();
                st.edit_mode = true;
                st.caret = 0;
            }
            asm_state
                .inner
                .borrow()
                .disasm_widget
                .clone()
                .unwrap()
                .queue_draw();
            // Open the pane via the window action so the real toggle runs.
            asm_window
                .lookup_action("toggle-disasm")
                .expect("disasm toggle")
                .activate(None);
            assert!(
                pump_until(3000, &|| {
                    let st = asm_state.inner.borrow();
                    st.disasm_enabled
                        && st
                            .disasm_lines
                            .first()
                            .is_some_and(|l| l.offset == 0 && l.len == 3)
                }),
                "assembling fixture did not decode"
            );
            assert_eq!(
                asm_state.current_disasm_instruction().unwrap(),
                (0, 3, "mov rax,rbx".to_string())
            );
            let read_live = |app: &AppState| -> Vec<u8> {
                let (document, len) = {
                    let st = app.inner.borrow();
                    (st.document.clone().unwrap(), st.file_len)
                };
                let mut bytes = vec![0u8; len as usize];
                let doc = document.lock().unwrap();
                let n = doc.read_at(0, &mut bytes).unwrap();
                bytes.truncate(n);
                bytes
            };

            // View mode blocks assembling.
            asm_state.inner.borrow_mut().edit_mode = false;
            assert!(asm_state.prepare_instruction_edit("nop").is_err());
            assert_eq!(read_live(&asm_state).len(), 64);
            asm_state.inner.borrow_mut().edit_mode = true;

            // The window exposes the command and its menu entry.
            let edit_action = asm_window
                .lookup_action("edit-instruction")
                .expect("win.edit-instruction action");
            edit_action.activate(None);
            assert!(
                pump_until(1000, &|| {
                    gtk::Window::list_toplevels().iter().any(|w| {
                        w.downcast_ref::<gtk::Dialog>()
                            .is_some_and(|d| d.title().as_deref() == Some("Edit Instruction"))
                    })
                }),
                "edit-instruction dialog did not open"
            );
            let dialog = gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|w| {
                    w.downcast::<gtk::Dialog>()
                        .ok()
                        .filter(|d| d.title().as_deref() == Some("Edit Instruction"))
                })
                .expect("edit instruction dialog");
            fn find_entry(root: &Widget) -> Option<Entry> {
                if let Some(entry) = root.downcast_ref::<Entry>() {
                    return Some(entry.clone());
                }
                let mut child = root.first_child();
                while let Some(widget) = child {
                    if let Some(found) = find_entry(&widget) {
                        return Some(found);
                    }
                    child = widget.next_sibling();
                }
                None
            }
            let entry = find_entry(dialog.upcast_ref::<Widget>()).expect("dialog entry");
            assert_eq!(entry.text().as_str(), "mov rax,rbx");

            // Invalid assembly reports an error in the dialog and leaves the
            // document and the dialog untouched.
            entry.set_text("frobnicate");
            dialog.response(ResponseType::Ok);
            for _ in 0..5 {
                while glib::MainContext::default().iteration(false) {}
            }
            assert_eq!(read_live(&asm_state).len(), 64);
            assert!(dialog.is_visible(), "dialog must stay open on error");
            assert_eq!(asm_state.inner.borrow().file_len, 64);

            // Length-changing edit through the dialog: grow the 3-byte mov
            // into a 10-byte mov imm64.
            entry.set_text("mov rax, 1122334455667788h");
            dialog.response(ResponseType::Ok);
            assert!(
                pump_until(2000, &|| asm_state.inner.borrow().file_len == 71),
                "dialog assemble did not grow the document"
            );
            assert!(
                !gtk::Window::list_toplevels()
                    .iter()
                    .any(|w| w.downcast_ref::<gtk::Dialog>()
                        .is_some_and(|d| d.title().as_deref() == Some("Edit Instruction"))),
                "dialog must close after a successful assemble"
            );
            let grown = read_live(&asm_state);
            assert_eq!(
                &grown[0..10],
                &[0x48, 0xB8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
            );
            assert_eq!(grown[10], 0x90, "following bytes shift by the grown size");
            assert_eq!(grown[11], 0xC3);
            assert_eq!(
                std::fs::read(&asm_path).unwrap(),
                fixture,
                "assembling edits in memory, not the disk file"
            );
            assert_eq!(asm_state.inner.borrow().caret, 0);
            assert!(asm_state.inner.borrow().document.as_ref().unwrap().lock().unwrap().is_dirty());
            assert!(
                pump_until(3000, &|| {
                    asm_state
                        .inner
                        .borrow()
                        .disasm_lines
                        .first()
                        .is_some_and(|l| l.offset == 0 && l.len == 10)
                }),
                "disassembly did not re-decode the assembled instruction"
            );

            // Undo restores the old instruction and length; redo re-applies.
            asm_state.undo(&asm_grid).unwrap();
            {
                let st = asm_state.inner.borrow();
                assert_eq!(st.file_len, 64);
                assert_eq!(&read_live(&asm_state)[0..3], &[0x48, 0x89, 0xD8]);
            }
            asm_state.redo(&asm_grid).unwrap();
            assert_eq!(asm_state.inner.borrow().file_len, 71);
            assert!(
                pump_until(3000, &|| {
                    asm_state
                        .inner
                        .borrow()
                        .disasm_lines
                        .first()
                        .is_some_and(|l| l.offset == 0 && l.len == 10)
                }),
                "redo did not re-decode"
            );

            fn find_dialog(title: &str) -> Option<gtk::Dialog> {
                gtk::Window::list_toplevels().into_iter().find_map(|w| {
                    w.downcast::<gtk::Dialog>()
                        .ok()
                        .filter(|d| d.title().as_deref() == Some(title))
                })
            }

            // Shorter encoding: replacing the 10-byte mov with a 1-byte nop
            // must warn; filling the rest with NOPs keeps the 10-byte slot.
            asm_state.inner.borrow_mut().caret = 0;
            let plan = asm_state.prepare_instruction_edit("nop").unwrap();
            assert!(plan.needs_nop_padding());
            assert_eq!(plan.padding_len(), 9);
            assert_eq!(plan.bytes, vec![0x90]);
            assert_eq!(plan.final_bytes(false), vec![0x90]);
            let padded = plan.final_bytes(true);
            assert_eq!(padded.len(), 10);
            assert!(padded[..1] == [0x90] && padded[1..].iter().all(|&b| b == 0x90));

            edit_action.activate(None);
            assert!(
                pump_until(1000, &|| find_dialog("Edit Instruction").is_some()),
                "second edit dialog did not open"
            );
            let fill_dialog = find_dialog("Edit Instruction").unwrap();
            let fill_entry =
                find_entry(fill_dialog.upcast_ref::<Widget>()).expect("fill dialog entry");
            fill_entry.set_text("nop");
            fill_dialog.response(ResponseType::Ok);
            assert!(
                pump_until(1000, &|| find_dialog("Shorter instruction").is_some()),
                "shorter-encoding warning did not appear"
            );
            assert_eq!(
                read_live(&asm_state).len(),
                71,
                "document must not change before the padding choice"
            );
            find_dialog("Shorter instruction")
                .unwrap()
                .response(ResponseType::Yes);
            assert!(
                pump_until(3000, &|| {
                    let st = asm_state.inner.borrow();
                    st.file_len == 71
                        && st
                            .disasm_lines
                            .first()
                            .is_some_and(|l| l.offset == 0 && l.len == 1 && l.asm == "nop")
                }),
                "NOP fill did not apply and re-decode"
            );
            assert!(
                find_dialog("Edit Instruction").is_none(),
                "edit dialog must close after filling with NOPs"
            );
            let filled = read_live(&asm_state);
            assert_eq!(filled.len(), 71, "fill keeps the document length");
            assert!(
                filled[..10].iter().all(|&b| b == 0x90),
                "remaining old slot bytes must be NOPs: {:02X?}",
                &filled[..12]
            );
            assert_eq!(filled[10], 0x90);
            assert_eq!(filled[11], 0xC3);
            assert_eq!(asm_state.inner.borrow().caret, 0);

            // Undo restores the grown 10-byte mov for the shrink test.
            asm_state.undo(&asm_grid).unwrap();
            assert_eq!(asm_state.inner.borrow().file_len, 71);
            assert_eq!(read_live(&asm_state)[0], 0x48);
            assert!(
                pump_until(3000, &|| {
                    asm_state
                        .inner
                        .borrow()
                        .disasm_lines
                        .first()
                        .is_some_and(|l| l.offset == 0 && l.len == 10)
                }),
                "undo did not re-decode the grown mov"
            );

            // Shrink option: the warning also allows removing the unused bytes.
            edit_action.activate(None);
            assert!(
                pump_until(1000, &|| find_dialog("Edit Instruction").is_some()),
                "third edit dialog did not open"
            );
            let shrink_dialog = find_dialog("Edit Instruction").unwrap();
            let shrink_entry =
                find_entry(shrink_dialog.upcast_ref::<Widget>()).expect("shrink dialog entry");
            shrink_entry.set_text("nop");
            shrink_dialog.response(ResponseType::Ok);
            assert!(
                pump_until(1000, &|| find_dialog("Shorter instruction").is_some()),
                "shorter-encoding warning did not appear for shrink"
            );
            find_dialog("Shorter instruction")
                .unwrap()
                .response(ResponseType::No);
            assert!(
                pump_until(3000, &|| {
                    let st = asm_state.inner.borrow();
                    st.file_len == 62
                        && st
                            .disasm_lines
                            .first()
                            .is_some_and(|l| l.offset == 0 && l.len == 1)
                }),
                "shrink option did not update and re-decode"
            );
            assert!(find_dialog("Edit Instruction").is_none());
            let shrunk = read_live(&asm_state);
            assert_eq!(&shrunk[0..3], &[0x90, 0x90, 0xC3]);

            // Undo the shrink and the grow back to the original fixture.
            asm_state.undo(&asm_grid).unwrap();
            asm_state.undo(&asm_grid).unwrap();
            assert_eq!(read_live(&asm_state), fixture);

            asm_window.destroy();
            std::fs::remove_file(&asm_path).ok();
        }

        match previous_config_home {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        std::fs::remove_dir_all(&config_dir).ok();
        std::fs::remove_file(&path).ok();
    }
}
