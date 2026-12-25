//! XML theme support for HexForge: parsing, discovery, and application.
//!
//! A theme is a small XML document (see `themes/light.xml` next to this
//! crate's `Cargo.toml` for the annotated format). Built-in themes are
//! embedded from that directory at compile time; user copies dropped into the search
//! directories below override them by `id`, so editing a theme file and
//! reloading (Settings, Appearance) is enough to restyle the editor:
//!
//! 1. `$HEXFORGE_THEME_PATH` (colon-separated)
//! 2. `$XDG_CONFIG_HOME/hexforge/themes` (default `~/.config/hexforge/themes`)
//! 3. `./themes` (development convenience, relative to the working directory)
//! 4. embedded built-ins
//!
//! The parser accepts a deliberate subset of XML (elements, quoted
//! attributes, comments, CDATA for the optional `css` block) and needs no
//! external dependency, matching the hand-rolled plugin manifest parser.
//!
//! Applying a theme sets the GTK dark-chrome preference from its variant,
//! installs a `CssProvider` with rules for the `.hexforge-root` class plus
//! any raw `css` block, and supplies the hex-grid colours the snapshot
//! code draws with.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// Roles a `<color>` element may assign. Anything else is a parse error so
/// a typo in an edited file is reported instead of silently ignored.
const KNOWN_ROLES: &[&str] = &[
    "background",
    "foreground",
    "offset",
    "caret",
    "selection-range",
    "search-highlight",
    "comment",
    "byte-zero",
    "byte-printable",
    "byte-whitespace",
    "byte-control",
    "byte-high",
];

/// Embedded built-in themes, in display order. The XML files under this
/// crate's `themes/` directory are the single source of truth: they are
/// compiled in here and also discovered at runtime from `./themes` when
/// running from a directory containing a `themes/` folder. They must live
/// inside the crate (not the workspace root) because `cargo publish` only
/// packages files under the package root — a workspace-root `themes/`
/// builds in a checkout but is missing from the published tarball.
pub const BUILTIN_THEMES: &[(&str, &str)] = &[
    ("light", include_str!("../themes/light.xml")),
    ("dark", include_str!("../themes/dark.xml")),
    ("solarized-light", include_str!("../themes/solarized-light.xml")),
    ("solarized-dark", include_str!("../themes/solarized-dark.xml")),
    ("dracula", include_str!("../themes/dracula.xml")),
    ("high-contrast", include_str!("../themes/high-contrast.xml")),
];

/// Whether a theme is meant to sit on a light or a dark chrome. Drives
/// `gtk-application-prefer-dark-theme` and the fallbacks for roles a theme
/// file does not specify.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThemeVariant {
    Light,
    Dark,
}

impl ThemeVariant {
    pub fn is_dark(self) -> bool {
        matches!(self, ThemeVariant::Dark)
    }
}

/// One theme colour: 8-bit channels with an alpha byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ThemeRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> ThemeRgba {
    ThemeRgba { r, g, b, a }
}

impl ThemeRgba {
    /// Convert to the float colour the GSK snapshot code draws with.
    pub fn to_gdk(self) -> gtk::gdk::RGBA {
        gtk::gdk::RGBA::new(
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        )
    }

    /// 16-bit channels for `pango::AttrColor` (which has no alpha).
    pub fn rgb16(self) -> (u16, u16, u16) {
        (
            u16::from(self.r) * 257,
            u16::from(self.g) * 257,
            u16::from(self.b) * 257,
        )
    }

    /// CSS colour literal: `#rrggbb` when opaque, otherwise `rgba(...)`.
    pub fn to_css(self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!(
                "rgba({}, {}, {}, {:.3})",
                self.r,
                self.g,
                self.b,
                f32::from(self.a) / 255.0
            )
        }
    }
}

/// A fully resolved theme: every required role present, optional roles
/// either set from the file or left as `None` (byte-class colours) /
/// filled from the variant defaults (the rest).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub id: String,
    pub name: String,
    pub variant: ThemeVariant,
    pub background: ThemeRgba,
    pub foreground: ThemeRgba,
    pub offset: ThemeRgba,
    pub caret: ThemeRgba,
    pub selection_range: ThemeRgba,
    pub search_highlight: ThemeRgba,
    pub comment: ThemeRgba,
    pub byte_zero: Option<ThemeRgba>,
    pub byte_printable: Option<ThemeRgba>,
    pub byte_whitespace: Option<ThemeRgba>,
    pub byte_control: Option<ThemeRgba>,
    pub byte_high: Option<ThemeRgba>,
    /// Extra raw CSS from an optional `css` element, appended after the
    /// generated `.hexforge-root` rules.
    pub css: Option<String>,
    /// File this theme was loaded from; `None` for embedded built-ins.
    pub source_path: Option<PathBuf>,
}

impl Theme {
    /// Colour for a byte class, when the theme defines one. `None` means
    /// "draw in the foreground colour".
    pub fn byte_color(&self, class: hexcore::ByteClass) -> Option<ThemeRgba> {
        match class {
            hexcore::ByteClass::Zero => self.byte_zero,
            hexcore::ByteClass::Printable => self.byte_printable,
            hexcore::ByteClass::Whitespace => self.byte_whitespace,
            hexcore::ByteClass::Control => self.byte_control,
            hexcore::ByteClass::High => self.byte_high,
        }
    }

    pub fn has_byte_colors(&self) -> bool {
        self.byte_zero.is_some()
            || self.byte_printable.is_some()
            || self.byte_whitespace.is_some()
            || self.byte_control.is_some()
            || self.byte_high.is_some()
    }

    /// Human-readable origin for the settings dialog: the file path, or
    /// "built-in" for an embedded theme.
    pub fn source_label(&self) -> String {
        match &self.source_path {
            Some(path) => path.display().to_string(),
            None => "built-in".to_string(),
        }
    }

    /// CSS installed for the application. Colours the root widget (which
    /// carries the `hexforge-root` class and backs the header, search bar,
    /// and sidebar) so the chrome follows the theme beyond the grid, then
    /// appends any raw `css` block from the theme file.
    pub fn css_text(&self) -> String {
        let mut css = format!(
            ".hexforge-root {{ background-color: {}; color: {}; }}\n",
            self.background.to_css(),
            self.foreground.to_css()
        );
        // GTK 4.24+ warns when a theme's scrollbar slider border plus
        // negative margins yields a negative measured minimum size (Breeze
        // sets `margin: -9px; border: 5px solid transparent` around a 6px
        // slider, giving 6 + 10 - 18 = -2). Floor only the perpendicular
        // thickness so the slider's minimum length keeps the theme's value.
        css.push_str(
            "scrollbar.vertical slider { min-width: 8px; }\n\
             scrollbar.horizontal slider { min-height: 8px; }\n",
        );
        if let Some(raw) = &self.css {
            css.push_str(raw);
            css.push('\n');
        }
        css
    }
}

/// Fallback colours for the optional non-byte roles, selected by variant.
/// A theme file only has to provide `background` and `foreground`.
fn variant_defaults(variant: ThemeVariant) -> (ThemeRgba, ThemeRgba, ThemeRgba, ThemeRgba, ThemeRgba) {
    // (offset, caret, selection-range, search-highlight, comment)
    match variant {
        ThemeVariant::Light => (
            rgba(0x6E, 0x75, 0x85, 255),
            rgba(0x2B, 0x6E, 0xCB, 235),
            rgba(0x2B, 0x6E, 0xCB, 89),
            rgba(0xF5, 0xB8, 0x2E, 82),
            rgba(0x2E, 0x7D, 0x32, 255),
        ),
        ThemeVariant::Dark => (
            rgba(0x85, 0x85, 0x85, 255),
            rgba(0x26, 0x4F, 0x78, 235),
            rgba(0x26, 0x4F, 0x78, 115),
            rgba(0xF5, 0xB8, 0x2E, 89),
            rgba(0x8C, 0xC9, 0x8C, 255),
        ),
    }
}

/// The theme used when the configured id cannot be found: the built-in
/// Light palette, constructed in code so startup never depends on parsing
/// succeeding (a test keeps it identical to `themes/light.xml`).
pub fn fallback_theme() -> Theme {
    Theme {
        id: "light".to_string(),
        name: "Light".to_string(),
        variant: ThemeVariant::Light,
        background: rgba(0xFF, 0xFF, 0xFF, 255),
        foreground: rgba(0x1F, 0x23, 0x28, 255),
        offset: rgba(0x6E, 0x75, 0x85, 255),
        caret: rgba(0x2B, 0x6E, 0xCB, 235),
        selection_range: rgba(0x2B, 0x6E, 0xCB, 89),
        search_highlight: rgba(0xF5, 0xB8, 0x2E, 82),
        comment: rgba(0x2E, 0x7D, 0x32, 255),
        byte_zero: Some(rgba(0x8A, 0x91, 0x99, 255)),
        byte_printable: Some(rgba(0x1F, 0x23, 0x28, 255)),
        byte_whitespace: Some(rgba(0x6E, 0x75, 0x85, 255)),
        byte_control: Some(rgba(0xC2, 0x41, 0x0C, 255)),
        byte_high: Some(rgba(0x6D, 0x28, 0xD9, 255)),
        css: None,
        source_path: None,
    }
}

/// Look up an embedded built-in theme by id.
pub fn builtin_theme(id: &str) -> Option<Theme> {
    let (_, text) = BUILTIN_THEMES.iter().find(|(builtin_id, _)| *builtin_id == id)?;
    parse_theme_str(text, None).ok()
}

/// All discovered themes plus the files that failed to parse (reported in
/// the settings dialog so an editing mistake is visible, not silent).
#[derive(Clone, Debug, Default)]
pub struct ThemeCatalog {
    /// Built-ins first (in `BUILTIN_THEMES` order, with file overrides in
    /// their slot), then file themes sorted by name.
    pub themes: Vec<Theme>,
    pub errors: Vec<String>,
}

impl ThemeCatalog {
    pub fn get(&self, id: &str) -> Option<&Theme> {
        self.themes.iter().find(|theme| theme.id == id)
    }

    /// The theme for `id`, or the Light fallback when it is unknown.
    pub fn resolve(&self, id: &str) -> Theme {
        self.get(id)
            .cloned()
            .or_else(|| builtin_theme("light"))
            .unwrap_or_else(fallback_theme)
    }
}

/// Directories searched for user theme files, in priority order (first
/// definition of an id wins).
pub fn theme_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = std::env::var_os("HEXFORGE_THEME_PATH") {
        for part in std::env::split_paths(&path) {
            if !part.as_os_str().is_empty() {
                dirs.push(part);
            }
        }
    }
    if let Some(base) = config_base() {
        dirs.push(base.join("hexforge").join("themes"));
    }
    dirs.push(PathBuf::from("themes"));
    dirs
}

fn config_base() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// Discover themes from the default search directories plus the embedded
/// built-ins.
pub fn discover_themes() -> ThemeCatalog {
    collect_from_dirs(&theme_search_dirs())
}

fn collect_from_dirs(dirs: &[PathBuf]) -> ThemeCatalog {
    let mut by_id: BTreeMap<String, Theme> = BTreeMap::new();
    let mut errors = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let path = entry.path();
            let is_xml = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"));
            if !is_xml {
                continue;
            }
            let parsed = fs::read_to_string(&path)
                .map_err(|err| err.to_string())
                .and_then(|text| parse_theme_str(&text, Some(path.clone())));
            match parsed {
                Ok(theme) => {
                    by_id.entry(theme.id.clone()).or_insert(theme);
                }
                Err(error) => {
                    eprintln!("hexforge: ignoring theme {}: {error}", path.display());
                    errors.push(format!("{}: {error}", path.display()));
                }
            }
        }
    }

    let mut themes = Vec::new();
    for (builtin_id, text) in BUILTIN_THEMES {
        if let Some(override_theme) = by_id.remove(*builtin_id) {
            themes.push(override_theme);
        } else {
            match parse_theme_str(text, None) {
                Ok(theme) => themes.push(theme),
                Err(error) => {
                    eprintln!("hexforge: built-in theme {builtin_id} failed to parse: {error}");
                    errors.push(format!("built-in theme {builtin_id}: {error}"));
                }
            }
        }
    }
    let mut rest: Vec<Theme> = by_id.into_values().collect();
    rest.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    themes.extend(rest);
    ThemeCatalog { themes, errors }
}

/// Set the GTK chrome dark/light preference on `settings`. GTK 4.20+
/// replaces the deprecated `gtk-application-prefer-dark-theme` boolean with
/// the `gtk-interface-color-scheme` enum (1 = default, 2 = dark, 3 = light);
/// older GTK (Ubuntu 22.04 ships 4.6) only has the boolean. Feature-detect
/// the property at runtime so the crate keeps targeting GTK 4.0 APIs.
fn set_dark_chrome(settings: &gtk::Settings, dark: bool) {
    use glib::prelude::ObjectExt;
    use glib::translate::ToGlibPtrMut;

    const PROPERTY: &str = "gtk-interface-color-scheme";
    if let Some(pspec) = settings.find_property(PROPERTY) {
        // GtkInterfaceColorScheme::Dark / Light.
        let mut value = glib::Value::from_type(pspec.value_type());
        unsafe {
            glib::gobject_ffi::g_value_set_enum(
                value.to_glib_none_mut().0,
                if dark { 2 } else { 3 },
            );
        }
        settings.set_property_from_value(PROPERTY, &value);
    } else {
        settings.set_gtk_application_prefer_dark_theme(dark);
    }
}

/// Install `theme` on the default display: set the GTK dark-chrome
/// preference, replace the previously installed provider (if any) with a
/// fresh one carrying the theme CSS, and return the new provider so the
/// caller can remove it on the next switch. No-op without a display.
pub fn apply_to_display(theme: &Theme, old: Option<&gtk::CssProvider>) -> Option<gtk::CssProvider> {
    if !gtk::is_initialized() {
        return None;
    }
    if let Some(settings) = gtk::Settings::default() {
        set_dark_chrome(&settings, theme.variant.is_dark());
    }
    let display = gtk::gdk::Display::default()?;
    if let Some(old) = old {
        gtk::style_context_remove_provider_for_display(&display, old);
    }
    let provider = gtk::CssProvider::new();
    // `load_from_data` is the GTK 4.0 API; `load_from_string` needs 4.12.
    provider.load_from_data(&theme.css_text());
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    Some(provider)
}

// ---- XML subset parser (no external dependencies) ----

/// Parse one theme document. `source_path` is recorded on the theme for
/// display in settings; pass `None` for embedded documents.
pub fn parse_theme_str(text: &str, source_path: Option<PathBuf>) -> Result<Theme, String> {
    let mut rest = text;
    let mut root_attrs: Option<BTreeMap<String, String>> = None;
    let mut colors: BTreeMap<String, ThemeRgba> = BTreeMap::new();
    let mut css_parts: Vec<String> = Vec::new();
    let mut in_css = false;

    while let Some(lt) = rest.find('<') {
        if in_css {
            css_parts.push(rest[..lt].to_string());
        }
        rest = &rest[lt..];
        if let Some(stripped) = rest.strip_prefix("<!--") {
            let end = stripped
                .find("-->")
                .ok_or_else(|| "unterminated XML comment".to_string())?;
            rest = &stripped[end + 3..];
            continue;
        }
        if let Some(stripped) = rest.strip_prefix("<![CDATA[") {
            let end = stripped
                .find("]]>")
                .ok_or_else(|| "unterminated CDATA section".to_string())?;
            if in_css {
                css_parts.push(stripped[..end].to_string());
            }
            rest = &stripped[end + 3..];
            continue;
        }
        if rest.starts_with("<?") || rest.starts_with("<!") {
            // Processing instruction or DOCTYPE: skip to the closing '>'.
            let end = rest
                .find('>')
                .ok_or_else(|| "unterminated declaration".to_string())?;
            rest = &rest[end + 1..];
            continue;
        }
        let gt = rest
            .find('>')
            .ok_or_else(|| "unterminated tag".to_string())?;
        let inside = rest[1..gt].trim();
        rest = &rest[gt + 1..];
        if let Some(name) = inside.strip_prefix('/') {
            let name = name.trim();
            if name == "css" {
                in_css = false;
            }
            if name == "hexforge-theme" || name == "theme" {
                break;
            }
            continue;
        }
        let self_closing = inside.ends_with('/');
        let core = if self_closing {
            inside[..inside.len() - 1].trim_end()
        } else {
            inside
        };
        let (name, attr_text) = match core.find(|c: char| c.is_whitespace()) {
            Some(pos) => (&core[..pos], &core[pos..]),
            None => (core, ""),
        };
        match name {
            "hexforge-theme" | "theme" => {
                if root_attrs.is_some() {
                    return Err(format!("duplicate <{name}> root element"));
                }
                root_attrs = Some(parse_attrs(attr_text)?);
            }
            "color" => {
                if root_attrs.is_none() {
                    return Err("<color> element outside the theme root".to_string());
                }
                let attrs = parse_attrs(attr_text)?;
                let role = attrs
                    .get("role")
                    .or_else(|| attrs.get("name"))
                    .cloned()
                    .ok_or_else(|| "<color> element without a role attribute".to_string())?;
                if !KNOWN_ROLES.contains(&role.as_str()) {
                    return Err(format!("unknown color role '{role}'"));
                }
                let text_value = if self_closing {
                    None
                } else {
                    let end = rest
                        .find("</color>")
                        .ok_or_else(|| format!("unterminated <color role=\"{role}\">"))?;
                    let value = rest[..end].trim().to_string();
                    rest = &rest[end + "</color>".len()..];
                    Some(value)
                };
                let raw = attrs
                    .get("value")
                    .cloned()
                    .or(text_value)
                    .ok_or_else(|| format!("<color role=\"{role}\"> without a value"))?;
                let color = parse_color(&raw, attrs.get("alpha").map(String::as_str))?;
                colors.insert(role, color);
            }
            "css" if !self_closing => {
                in_css = true;
            }
            _ => {
                // Unknown elements are ignored for forward compatibility.
            }
        }
    }

    let attrs = root_attrs.ok_or_else(|| "missing <hexforge-theme> root element".to_string())?;
    let id = attrs
        .get("id")
        .cloned()
        .ok_or_else(|| "missing required attribute 'id' on <hexforge-theme>".to_string())?;
    if !is_valid_theme_id(&id) {
        return Err(format!(
            "invalid theme id '{id}' (use lowercase letters, digits, '-' or '_')"
        ));
    }
    let name = attrs.get("name").cloned().unwrap_or_else(|| id.clone());
    let variant_raw = attrs.get("variant").map(String::as_str).unwrap_or("light");
    let variant = match variant_raw.trim().to_ascii_lowercase().as_str() {
        "light" => ThemeVariant::Light,
        "dark" => ThemeVariant::Dark,
        other => {
            return Err(format!(
                "invalid variant '{other}' (expected \"light\" or \"dark\")"
            ));
        }
    };
    let background = colors
        .get("background")
        .copied()
        .ok_or_else(|| "missing required color role 'background'".to_string())?;
    let foreground = colors
        .get("foreground")
        .copied()
        .ok_or_else(|| "missing required color role 'foreground'".to_string())?;
    let (offset, caret, selection_range, search_highlight, comment) = variant_defaults(variant);
    let pick = |role: &str, fallback: ThemeRgba| colors.get(role).copied().unwrap_or(fallback);
    let css_text = css_parts.join("\n");
    let css = (!css_text.trim().is_empty()).then(|| css_text.trim().to_string());
    Ok(Theme {
        id,
        name,
        variant,
        background,
        foreground,
        offset: pick("offset", offset),
        caret: pick("caret", caret),
        selection_range: pick("selection-range", selection_range),
        search_highlight: pick("search-highlight", search_highlight),
        comment: pick("comment", comment),
        byte_zero: colors.get("byte-zero").copied(),
        byte_printable: colors.get("byte-printable").copied(),
        byte_whitespace: colors.get("byte-whitespace").copied(),
        byte_control: colors.get("byte-control").copied(),
        byte_high: colors.get("byte-high").copied(),
        css,
        source_path,
    })
}

fn is_valid_theme_id(id: &str) -> bool {
    // Mirrors the plugin id rules: must start alphanumeric, then
    // lowercase letters, digits, '-' or '_'.
    let mut chars = id.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    id.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && id.chars().next().is_some_and(|c| !c.is_ascii_digit())
}

/// Parse `#RGB`, `#RRGGBB` or `#RRGGBBAA` (also `0xRRGGBB`), with an
/// optional separate alpha attribute in the range 0.0..=1.0 that wins
/// over any alpha encoded in the value.
fn parse_color(raw: &str, alpha_attr: Option<&str>) -> Result<ThemeRgba, String> {
    let value = raw.trim();
    let hex = value
        .strip_prefix('#')
        .or_else(|| value.strip_prefix("0x"))
        .ok_or_else(|| format!("invalid color value '{value}' (expected #RRGGBB)"))?;
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("invalid color value '{value}' (expected #RRGGBB)"));
    }
    let pair = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
    let (r, g, b, mut a) = match hex.len() {
        3 => {
            let nibble = |at: usize| {
                let digit = u8::from_str_radix(&hex[at..at + 1], 16).unwrap();
                digit * 17
            };
            (nibble(0), nibble(1), nibble(2), 255)
        }
        6 => (pair(0), pair(2), pair(4), 255),
        8 => (pair(0), pair(2), pair(4), pair(6)),
        _ => {
            return Err(format!(
                "invalid color value '{value}' (expected #RGB, #RRGGBB or #RRGGBBAA)"
            ));
        }
    };
    if let Some(alpha) = alpha_attr {
        let parsed: f32 = alpha
            .trim()
            .parse()
            .map_err(|_| format!("invalid alpha value '{alpha}' (expected 0.0 to 1.0)"))?;
        if !(0.0..=1.0).contains(&parsed) {
            return Err(format!(
                "alpha value '{alpha}' out of range (expected 0.0 to 1.0)"
            ));
        }
        a = (parsed * 255.0).round() as u8;
    }
    Ok(rgba(r, g, b, a))
}

/// Parse a tag's attribute text into a map, unescaping XML entities in
/// values. Both single and double quotes are accepted.
fn parse_attrs(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut attrs = BTreeMap::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let eq = rest
            .find('=')
            .ok_or_else(|| format!("malformed attribute list near '{rest}'"))?;
        let name = rest[..eq].trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(format!("malformed attribute name '{name}'"));
        }
        rest = rest[eq + 1..].trim_start();
        let quote = rest
            .chars()
            .next()
            .ok_or_else(|| format!("missing value for attribute '{name}'"))?;
        if quote != '"' && quote != '\'' {
            return Err(format!("value of attribute '{name}' must be quoted"));
        }
        let inner = &rest[quote.len_utf8()..];
        let end = inner
            .find(quote)
            .ok_or_else(|| format!("unterminated value of attribute '{name}'"))?;
        attrs.insert(name.to_string(), unescape_xml(&inner[..end]));
        rest = inner[end + 1..].trim_start();
    }
    Ok(attrs)
}

fn unescape_xml(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(semi) = rest.find(';') else {
            out.push_str(rest);
            break;
        };
        let entity = &rest[1..semi];
        let replacement: Option<String> = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" => Some("'".to_string()),
            _ => {
                let code = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    None
                };
                code.and_then(char::from_u32).map(|c| c.to_string())
            }
        };
        match replacement {
            Some(text) => out.push_str(&text),
            None => out.push_str(&rest[..=semi]),
        }
        rest = &rest[semi + 1..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn theme_doc(body: &str) -> String {
        format!(
            r##"<?xml version="1.0" encoding="UTF-8"?>
<!-- a comment with <tags> inside -->
<hexforge-theme id="test-theme" name="Test Theme" variant="dark" version="1">
{body}
</hexforge-theme>"##
        )
    }

    #[test]
    fn parses_documented_format() {
        let doc = theme_doc(
            r##"
  <color role="background" value="#112233"/>
  <color role="foreground">#EEE</color>
  <color role="offset" value="#44556680"/>
  <color role="caret" value="#778899" alpha="0.5"/>
  <color role="byte-zero" value="#0F0"/>
  <css>.hexforge-root { border: 0; }</css>"##,
        );
        let theme = parse_theme_str(&doc, None).unwrap();
        assert_eq!(theme.id, "test-theme");
        assert_eq!(theme.name, "Test Theme");
        assert_eq!(theme.variant, ThemeVariant::Dark);
        assert_eq!(theme.background, rgba(0x11, 0x22, 0x33, 255));
        assert_eq!(theme.foreground, rgba(0xEE, 0xEE, 0xEE, 255));
        assert_eq!(theme.offset, rgba(0x44, 0x55, 0x66, 0x80));
        assert_eq!(theme.caret, rgba(0x77, 0x88, 0x99, 128));
        assert_eq!(theme.byte_zero, Some(rgba(0x00, 0xFF, 0x00, 255)));
        assert_eq!(theme.css.as_deref(), Some(".hexforge-root { border: 0; }"));
    }

    #[test]
    fn attribute_entities_are_unescaped() {
        let doc = r##"<hexforge-theme id="salt" name="Salt &amp; Pepper &#8212; &#x2014;" variant="light">
  <color role="background" value="#FFFFFF"/>
  <color role="foreground" value="#000000"/>
</hexforge-theme>"##;
        let theme = parse_theme_str(doc, None).unwrap();
        assert_eq!(theme.name, "Salt & Pepper \u{2014} \u{2014}");
    }

    #[test]
    fn rejects_invalid_documents() {
        let cases: &[(&str, &str)] = &[
            ("<theme/>", "missing required attribute 'id'"),
            (
                "<not-a-theme><color role=\"background\" value=\"#000\"/></not-a-theme>",
                "<color> element outside the theme root",
            ),
            (
                "<not-a-theme></not-a-theme>",
                "missing <hexforge-theme> root element",
            ),
            (
                "<hexforge-theme id=\"Bad Id\" variant=\"light\"><color role=\"background\" value=\"#000\"/><color role=\"foreground\" value=\"#fff\"/></hexforge-theme>",
                "invalid theme id",
            ),
            (
                "<hexforge-theme id=\"ok\" variant=\"sepia\"><color role=\"background\" value=\"#000\"/><color role=\"foreground\" value=\"#fff\"/></hexforge-theme>",
                "invalid variant",
            ),
            (
                "<hexforge-theme id=\"ok\" variant=\"light\"><color role=\"background\" value=\"#GGGGGG\"/><color role=\"foreground\" value=\"#fff\"/></hexforge-theme>",
                "invalid color value",
            ),
            (
                "<hexforge-theme id=\"ok\" variant=\"light\"><color role=\"background\" value=\"#000\" alpha=\"1.5\"/><color role=\"foreground\" value=\"#fff\"/></hexforge-theme>",
                "out of range",
            ),
            (
                "<hexforge-theme id=\"ok\" variant=\"light\"><color role=\"background\" value=\"#000\"/><color role=\"foreground\" value=\"#fff\"/><color role=\"sparkles\" value=\"#fff\"/></hexforge-theme>",
                "unknown color role 'sparkles'",
            ),
            (
                "<hexforge-theme id=\"ok\" variant=\"light\"><color role=\"foreground\" value=\"#fff\"/></hexforge-theme>",
                "missing required color role 'background'",
            ),
            (
                "<hexforge-theme id=\"ok\" variant=\"light\"><color role=\"background\" value=\"#000\"/></hexforge-theme>",
                "missing required color role 'foreground'",
            ),
        ];
        for (doc, expected) in cases {
            let err = parse_theme_str(doc, None).unwrap_err();
            assert!(
                err.contains(expected),
                "expected error containing {expected:?}, got {err:?} for {doc:?}"
            );
        }
    }

    #[test]
    fn missing_optional_roles_use_variant_defaults() {
        let minimal = |variant: &str| {
            format!(
                "<hexforge-theme id=\"min\" variant=\"{variant}\"><color role=\"background\" value=\"#000000\"/><color role=\"foreground\" value=\"#FFFFFF\"/></hexforge-theme>"
            )
        };
        let light = parse_theme_str(&minimal("light"), None).unwrap();
        let dark = parse_theme_str(&minimal("dark"), None).unwrap();
        assert_eq!(light.offset, rgba(0x6E, 0x75, 0x85, 255));
        assert_eq!(dark.offset, rgba(0x85, 0x85, 0x85, 255));
        assert_ne!(light.caret, dark.caret);
        // Byte-class colours stay unset unless the file defines them, so
        // partial themes keep drawing every byte in the foreground colour.
        assert!(!light.has_byte_colors());
        assert_eq!(light.byte_color(hexcore::ByteClass::Printable), None);
    }

    #[test]
    fn builtins_parse_and_fallback_matches_light() {
        for (id, text) in BUILTIN_THEMES {
            let theme = parse_theme_str(text, None)
                .unwrap_or_else(|err| panic!("built-in theme {id} must parse: {err}"));
            assert_eq!(&theme.id, id);
            assert!(theme.source_path.is_none());
        }
        assert_eq!(builtin_theme("dark").unwrap().variant, ThemeVariant::Dark);
        assert_eq!(builtin_theme("light").unwrap().variant, ThemeVariant::Light);
        assert!(builtin_theme("no-such-theme").is_none());
        assert_eq!(fallback_theme(), builtin_theme("light").unwrap());
    }

    fn temp_dir(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "hexforge_theme_test_{}_{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_theme(dir: &std::path::Path, file: &str, id: &str, background: &str) {
        fs::write(
            dir.join(file),
            format!(
                "<hexforge-theme id=\"{id}\" name=\"{id}\" variant=\"dark\"><color role=\"background\" value=\"{background}\"/><color role=\"foreground\" value=\"#FFFFFF\"/></hexforge-theme>"
            ),
        )
        .unwrap();
    }

    #[test]
    fn discovery_loads_custom_themes_and_reports_errors() {
        let dir = temp_dir("discover");
        write_theme(&dir, "mine.xml", "mine", "#101010");
        write_theme(&dir, "override-dark.xml", "dark", "#123456");
        fs::write(dir.join("broken.xml"), "<hexforge-theme id=\"broken\">").unwrap();
        fs::write(dir.join("notes.txt"), "not a theme").unwrap();

        let catalog = collect_from_dirs(std::slice::from_ref(&dir));
        let mine = catalog.get("mine").expect("custom theme discovered");
        assert_eq!(mine.background, rgba(0x10, 0x10, 0x10, 255));
        assert_eq!(mine.source_path.as_deref(), Some(dir.join("mine.xml").as_path()));
        // A file theme with a built-in id overrides the embedded copy.
        assert_eq!(
            catalog.get("dark").unwrap().background,
            rgba(0x12, 0x34, 0x56, 255)
        );
        // Built-ins are present even with no other files.
        assert!(catalog.get("light").is_some());
        assert!(catalog.get("solarized-dark").is_some());
        // The broken file is reported, the .txt file ignored.
        assert_eq!(catalog.errors.len(), 1);
        assert!(catalog.errors[0].contains("broken.xml"), "{}", catalog.errors[0]);
        // Unknown ids resolve to the Light fallback.
        assert_eq!(catalog.resolve("does-not-exist").id, "light");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn css_and_gdk_conversions() {
        let theme = parse_theme_str(
            &theme_doc(
                r##"<color role="background" value="#FFFFFF"/><color role="foreground" value="#000000"/>
<css>.hexforge-root entry { color: red; }</css>"##,
            ),
            None,
        )
        .unwrap();
        let css = theme.css_text();
        assert!(css.contains(".hexforge-root { background-color: #ffffff; color: #000000; }"), "{css}");
        // The theme's raw CSS stays after the baseline rules so it can override them.
        let floor = css
            .find("scrollbar.vertical slider { min-width: 8px; }")
            .expect("vertical slider floor");
        assert!(css.contains("scrollbar.horizontal slider { min-height: 8px; }"), "{css}");
        assert!(floor < css.find("entry { color: red; }").unwrap(), "{css}");

        let caret = rgba(0x2B, 0x6E, 0xCB, 235);
        let gdk = caret.to_gdk();
        assert!((gdk.red() - 43.0 / 255.0).abs() < 0.001);
        assert!((gdk.green() - 110.0 / 255.0).abs() < 0.001);
        assert!((gdk.blue() - 203.0 / 255.0).abs() < 0.001);
        assert!((gdk.alpha() - 235.0 / 255.0).abs() < 0.001);
        assert_eq!(caret.rgb16(), (43 * 257, 110 * 257, 203 * 257));
        assert_eq!(caret.to_css(), "rgba(43, 110, 203, 0.922)");
        assert_eq!(rgba(0x11, 0x22, 0x33, 255).to_css(), "#112233");
    }
}
