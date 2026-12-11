use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::model::{Session, Tool};
use crate::search::TimeRange;

fn default_true() -> bool {
    true
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Remappable user actions in `thrdr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyAction {
    Star,
    Tags,
    Groups,
    Rename,
    Export,
    OpenWith,
    ToolFilter,
    TagFilter,
    StarFilter,
    Folders,
    TimeFilter,
    FindInSession,
    ClearQuery,
    Settings,
    Help,
}

impl KeyAction {
    pub const ALL: [KeyAction; 15] = [
        KeyAction::Star,
        KeyAction::Tags,
        KeyAction::Groups,
        KeyAction::Rename,
        KeyAction::Export,
        KeyAction::OpenWith,
        KeyAction::ToolFilter,
        KeyAction::TagFilter,
        KeyAction::StarFilter,
        KeyAction::Folders,
        KeyAction::TimeFilter,
        KeyAction::FindInSession,
        KeyAction::ClearQuery,
        KeyAction::Settings,
        KeyAction::Help,
    ];

    pub fn config_key(self) -> &'static str {
        match self {
            KeyAction::Star => "star",
            KeyAction::Tags => "tags",
            KeyAction::Groups => "groups",
            KeyAction::Rename => "rename",
            KeyAction::Export => "export",
            KeyAction::OpenWith => "open_with",
            KeyAction::ToolFilter => "tool_filter",
            KeyAction::TagFilter => "tag_filter",
            KeyAction::StarFilter => "star_filter",
            KeyAction::Folders => "folders",
            KeyAction::TimeFilter => "time_filter",
            KeyAction::FindInSession => "find_in_session",
            KeyAction::ClearQuery => "clear_query",
            KeyAction::Settings => "settings",
            KeyAction::Help => "help",
        }
    }

    pub fn from_config_key(raw: &str) -> Option<Self> {
        let key = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|a| a.config_key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            KeyAction::Star => "Star / unstar session",
            KeyAction::Tags => "Tags (create, toggle, color)",
            KeyAction::Groups => "Groups (create, assign, delete)",
            KeyAction::Rename => "Rename session (thrdr only)",
            KeyAction::Export => "Select mode (export / import)",
            KeyAction::OpenWith => "Open with / handoff",
            KeyAction::ToolFilter => "Cycle tool filter",
            KeyAction::TagFilter => "Cycle tag filter",
            KeyAction::StarFilter => "Toggle starred-only filter",
            KeyAction::Folders => "Toggle folder browser",
            KeyAction::TimeFilter => "Cycle time range",
            KeyAction::FindInSession => "Search within session",
            KeyAction::ClearQuery => "Clear search query",
            KeyAction::Settings => "Settings",
            KeyAction::Help => "Keybindings help",
        }
    }

    pub fn default_key(self) -> KeySpec {
        match self {
            KeyAction::Star => KeySpec::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            KeyAction::Tags => KeySpec::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            KeyAction::Groups => KeySpec::new(KeyCode::Char('g'), KeyModifiers::ALT),
            KeyAction::Rename => KeySpec::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            KeyAction::Export => KeySpec::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            KeyAction::OpenWith => KeySpec::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            KeyAction::ToolFilter => KeySpec::new(KeyCode::Tab, KeyModifiers::NONE),
            KeyAction::TagFilter => KeySpec::new(KeyCode::Tab, KeyModifiers::SHIFT),
            KeyAction::StarFilter => KeySpec::new(KeyCode::Char('s'), KeyModifiers::ALT),
            KeyAction::Folders => KeySpec::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            KeyAction::TimeFilter => KeySpec::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            KeyAction::FindInSession => KeySpec::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
            KeyAction::ClearQuery => KeySpec::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            KeyAction::Settings => KeySpec::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            KeyAction::Help => KeySpec::new(KeyCode::F(1), KeyModifiers::NONE),
        }
    }
}

/// Normalized keyboard shortcut specification stored in `config.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySpec {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

impl KeySpec {
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    /// Normalize a live terminal key event into a safe remappable binding.
    /// Rejects bare printable characters (which type into search) and Ctrl+C (quit).
    pub fn from_event(key: KeyEvent) -> Option<Self> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            KeyCode::BackTab if !ctrl && !alt => Some(Self::new(KeyCode::Tab, KeyModifiers::SHIFT)),
            KeyCode::Tab if !ctrl && !alt => Some(Self::new(
                KeyCode::Tab,
                if shift {
                    KeyModifiers::SHIFT
                } else {
                    KeyModifiers::NONE
                },
            )),
            KeyCode::F(n @ 1..=12) => {
                let mut mods = KeyModifiers::NONE;
                if ctrl {
                    mods |= KeyModifiers::CONTROL;
                }
                if alt {
                    mods |= KeyModifiers::ALT;
                }
                if shift {
                    mods |= KeyModifiers::SHIFT;
                }
                Some(Self::new(KeyCode::F(n), mods))
            }
            KeyCode::Enter if ctrl || alt || shift => {
                let mut mods = KeyModifiers::NONE;
                if ctrl {
                    mods |= KeyModifiers::CONTROL;
                }
                if alt {
                    mods |= KeyModifiers::ALT;
                }
                if shift {
                    mods |= KeyModifiers::SHIFT;
                }
                Some(Self::new(KeyCode::Enter, mods))
            }
            KeyCode::Char(c) if ctrl || alt => {
                let norm = c.to_ascii_lowercase();
                if norm.is_control() {
                    return None;
                }
                if ctrl && !alt && norm == 'c' {
                    return None;
                }
                let mut mods = KeyModifiers::NONE;
                if ctrl {
                    mods |= KeyModifiers::CONTROL;
                }
                if alt {
                    mods |= KeyModifiers::ALT;
                }
                Some(Self::new(KeyCode::Char(norm), mods))
            }
            _ => None,
        }
    }

    /// Parse a human-friendly shortcut string such as `"ctrl+s"`, `"alt+g"`, `"shift+tab"`, `"f1"`, or `"^s"`.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix('^')
            && rest.chars().count() == 1
        {
            let ch = rest.chars().next()?;
            return Self::from_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
        }

        let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
            return None;
        }

        let mut mods = KeyModifiers::NONE;
        for &part in &parts[..parts.len() - 1] {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "c" => mods |= KeyModifiers::CONTROL,
                "alt" | "meta" | "opt" | "option" | "m" => mods |= KeyModifiers::ALT,
                "shift" | "s" => mods |= KeyModifiers::SHIFT,
                _ => return None,
            }
        }

        let key_part = parts[parts.len() - 1];
        let lower = key_part.to_ascii_lowercase();
        let code = match lower.as_str() {
            "tab" => KeyCode::Tab,
            "backtab" => {
                mods |= KeyModifiers::SHIFT;
                KeyCode::Tab
            }
            "enter" | "return" => KeyCode::Enter,
            "space" => KeyCode::Char(' '),
            s if s.starts_with('f') && s.len() <= 3 => {
                let n: u8 = s[1..].parse().ok()?;
                if !(1..=12).contains(&n) {
                    return None;
                }
                KeyCode::F(n)
            }
            _ if key_part.chars().count() == 1 => {
                KeyCode::Char(key_part.chars().next()?.to_ascii_lowercase())
            }
            _ => return None,
        };

        Self::from_event(KeyEvent::new(code, mods))
    }

    /// Canonical lowercase config string (`"ctrl+s"`, `"alt+g"`, `"shift+tab"`, `"f1"`).
    pub fn to_config_string(self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("ctrl".to_string());
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("alt".to_string());
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            parts.push("shift".to_string());
        }
        let key_name = match self.code {
            KeyCode::Tab => "tab".to_string(),
            KeyCode::Enter => "enter".to_string(),
            KeyCode::F(n) => format!("f{n}"),
            KeyCode::Char(' ') => "space".to_string(),
            KeyCode::Char(c) => c.to_string(),
            _ => String::new(),
        };
        parts.push(key_name);
        parts.join("+")
    }

    /// Compact TUI badge label (`"^S"`, `"Alt+g"`, `"⇧Tab"`, `"F1"`, `"^/"`).
    pub fn display_label(self) -> String {
        let ctrl = self.modifiers.contains(KeyModifiers::CONTROL);
        let alt = self.modifiers.contains(KeyModifiers::ALT);
        let shift = self.modifiers.contains(KeyModifiers::SHIFT);

        match self.code {
            KeyCode::Tab if shift && !ctrl && !alt => "⇧Tab".to_string(),
            KeyCode::Tab if !ctrl && !alt => "Tab".to_string(),
            KeyCode::Enter => {
                let mut out = String::new();
                if ctrl {
                    out.push('^');
                }
                if alt {
                    out.push_str("Alt+");
                }
                if shift {
                    out.push('⇧');
                }
                out.push('⏎');
                out
            }
            KeyCode::F(n) => {
                let mut out = String::new();
                if ctrl {
                    out.push('^');
                }
                if alt {
                    out.push_str("Alt+");
                }
                if shift {
                    out.push('⇧');
                }
                out.push_str(&format!("F{n}"));
                out
            }
            KeyCode::Char(c) => {
                let key_disp = if c == ' ' {
                    "Space".to_string()
                } else if ctrl && !alt && c.is_ascii_alphabetic() {
                    c.to_ascii_uppercase().to_string()
                } else {
                    c.to_string()
                };
                match (ctrl, alt) {
                    (true, false) => format!("^{key_disp}"),
                    (false, true) => format!("Alt+{key_disp}"),
                    (true, true) => format!("^Alt+{key_disp}"),
                    (false, false) => key_disp,
                }
            }
            _ => self.to_config_string(),
        }
    }

    /// Check whether a terminal `KeyEvent` matches this binding.
    pub fn matches(self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        let want_ctrl = self.modifiers.contains(KeyModifiers::CONTROL);
        let want_alt = self.modifiers.contains(KeyModifiers::ALT);
        let want_shift = self.modifiers.contains(KeyModifiers::SHIFT);

        match self.code {
            KeyCode::Tab if want_shift && !want_ctrl && !want_alt => {
                (key.code == KeyCode::BackTab && !ctrl && !alt)
                    || (key.code == KeyCode::Tab && shift && !ctrl && !alt)
            }
            KeyCode::Tab => {
                key.code == KeyCode::Tab
                    && ctrl == want_ctrl
                    && alt == want_alt
                    && shift == want_shift
            }
            KeyCode::Char('/') if want_ctrl && !want_alt => {
                // Unix terminals encode Ctrl+/ as 0x1F (decoded as Ctrl+'7' or Ctrl+'_').
                ctrl && !alt && matches!(key.code, KeyCode::Char('/' | '_' | '7'))
            }
            KeyCode::Char(expected) => {
                ctrl == want_ctrl
                    && alt == want_alt
                    && matches!(key.code, KeyCode::Char(actual) if actual.eq_ignore_ascii_case(&expected))
            }
            KeyCode::Enter | KeyCode::F(_) => {
                key.code == self.code
                    && ctrl == want_ctrl
                    && alt == want_alt
                    && shift == want_shift
            }
            _ => key.code == self.code && key.modifiers == self.modifiers,
        }
    }
}

/// Customizable keybinding overrides layered on top of built-in defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keybinds {
    overrides: BTreeMap<KeyAction, KeySpec>,
}

impl Keybinds {
    pub fn is_default(&self) -> bool {
        self.overrides.is_empty()
    }

    pub fn custom_count(&self) -> usize {
        self.overrides.len()
    }

    pub fn is_customized(&self, action: KeyAction) -> bool {
        self.overrides.contains_key(&action)
    }

    pub fn get(&self, action: KeyAction) -> KeySpec {
        self.overrides
            .get(&action)
            .copied()
            .unwrap_or_else(|| action.default_key())
    }

    pub fn label(&self, action: KeyAction) -> String {
        self.get(action).display_label()
    }

    pub fn matches(&self, action: KeyAction, key: KeyEvent) -> bool {
        self.get(action).matches(key)
    }

    pub fn find_conflict(&self, action: KeyAction, spec: KeySpec) -> Option<KeyAction> {
        KeyAction::ALL
            .into_iter()
            .find(|&other| other != action && self.get(other) == spec)
    }

    pub fn set(&mut self, action: KeyAction, spec: KeySpec) {
        if spec == action.default_key() {
            self.overrides.remove(&action);
        } else {
            self.overrides.insert(action, spec);
        }
    }

    pub fn reset(&mut self, action: KeyAction) {
        self.overrides.remove(&action);
    }

    pub fn reset_all(&mut self) {
        self.overrides.clear();
    }
}

impl Serialize for Keybinds {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let map: BTreeMap<&'static str, String> = self
            .overrides
            .iter()
            .map(|(&action, &spec)| (action.config_key(), spec.to_config_string()))
            .collect();
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Keybinds {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = BTreeMap::<String, String>::deserialize(deserializer)?;
        let mut kb = Keybinds::default();
        for (k, v) in raw {
            if let Some(action) = KeyAction::from_config_key(&k)
                && let Some(spec) = KeySpec::parse(&v)
            {
                kb.set(action, spec);
            }
        }
        Ok(kb)
    }
}

/// Persistent user preferences stored in `~/.config/thrdr/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub show_subagents: bool,
    #[serde(default)]
    pub default_tool: Option<Tool>,
    #[serde(default)]
    pub default_time_range: TimeRange,
    #[serde(default = "default_true")]
    pub show_resume_cmd: bool,
    #[serde(default = "default_true")]
    pub pin_starred: bool,
    #[serde(default, skip_serializing_if = "Keybinds::is_default")]
    pub keybinds: Keybinds,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            show_subagents: false,
            default_tool: None,
            default_time_range: TimeRange::All,
            show_resume_cmd: true,
            pin_starred: true,
            keybinds: Keybinds::default(),
        }
    }
}

impl Settings {
    /// Default config path: `~/.config/thrdr/config.json` (or platform config dir).
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir()
            .or_else(dirs::home_dir)
            .map(|base| base.join("thrdr").join("config.json"))
    }

    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::other(format!("serialize settings: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }
}

/// Curated ANSI tag colors so tags look crisp and adapt to any terminal theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TagColor {
    Red,
    Yellow,
    Green,
    #[default]
    Cyan,
    Blue,
    Magenta,
    White,
}

impl TagColor {
    pub const ALL: [TagColor; 7] = [
        TagColor::Red,
        TagColor::Yellow,
        TagColor::Green,
        TagColor::Cyan,
        TagColor::Blue,
        TagColor::Magenta,
        TagColor::White,
    ];

    pub fn to_ratatui(self) -> Color {
        match self {
            TagColor::Red => Color::Red,
            TagColor::Yellow => Color::Yellow,
            TagColor::Green => Color::Green,
            TagColor::Cyan => Color::Cyan,
            TagColor::Blue => Color::Blue,
            TagColor::Magenta => Color::Magenta,
            TagColor::White => Color::White,
        }
    }

    pub fn step(self, delta: isize) -> Self {
        let idx = Self::ALL
            .iter()
            .position(|&c| c == self)
            .unwrap_or(0) as isize;
        let next = (idx + delta).rem_euclid(Self::ALL.len() as isize) as usize;
        Self::ALL[next]
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub starred: bool,
}

impl SessionMeta {
    pub fn is_empty(&self) -> bool {
        self.alias.is_none() && self.tags.is_empty() && self.group.is_none() && !self.starred
    }
}

/// Local thrdr-only metadata (aliases, colored tags, groups, stars). Never touches agent session files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetaStore {
    #[serde(default)]
    pub tags: BTreeMap<String, TagColor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionMeta>,
}

impl MetaStore {
    /// Default storage path: `~/.local/share/thrdr/meta.json` (or platform data dir).
    pub fn default_path() -> Option<PathBuf> {
        dirs::data_local_dir()
            .or_else(dirs::home_dir)
            .map(|base| base.join("thrdr").join("meta.json"))
    }

    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// Persist atomically via a temp file + rename so crashes never corrupt `meta.json`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::other(format!("serialize meta: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }

    pub fn tag_color(&self, name: &str) -> TagColor {
        self.tags.get(name).copied().unwrap_or(TagColor::Cyan)
    }

    pub fn all_tag_names(&self) -> Vec<String> {
        self.tags.keys().cloned().collect()
    }

    pub fn all_group_names(&self) -> Vec<String> {
        let mut out = self.groups.clone();
        for meta in self.sessions.values() {
            if let Some(g) = &meta.group
                && !out.iter().any(|existing| existing.eq_ignore_ascii_case(g))
            {
                out.push(g.clone());
            }
        }
        out
    }

    pub fn find_group(&self, name: &str) -> Option<String> {
        let norm = normalize_group(name)?;
        self.all_group_names()
            .into_iter()
            .find(|g| g.eq_ignore_ascii_case(&norm))
    }

    /// Apply stored aliases, tags, groups, and star flags onto discovered sessions.
    pub fn apply_to_sessions(&self, sessions: &mut [Session]) {
        for s in sessions {
            let key = s.storage_key();
            if let Some(meta) = self.sessions.get(&key) {
                s.set_alias(meta.alias.clone());
                s.set_tags(meta.tags.clone());
                s.set_group(meta.group.clone());
                s.set_starred(meta.starred);
            } else {
                s.set_group(None);
                s.set_starred(false);
            }
        }
    }

    /// Set or clear a thrdr-only display title override for `session`.
    pub fn set_alias(&mut self, session: &mut Session, alias: Option<String>) {
        let cleaned = alias
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != &session.original_title);

        let key = session.storage_key();
        let entry = self.sessions.entry(key.clone()).or_default();
        entry.alias = cleaned.clone();
        if entry.is_empty() {
            self.sessions.remove(&key);
        }
        session.set_alias(cleaned);
    }

    /// Toggle the starred/favorite state for `session`. Returns `true` if now starred.
    pub fn toggle_star(&mut self, session: &mut Session) -> bool {
        let key = session.storage_key();
        let entry = self.sessions.entry(key.clone()).or_default();
        entry.starred = !entry.starred;
        let starred = entry.starred;
        if entry.is_empty() {
            self.sessions.remove(&key);
        }
        session.set_starred(starred);
        starred
    }

    /// Create a tag (if new) with `color` and attach it to `session`.
    pub fn create_and_assign_tag(
        &mut self,
        session: &mut Session,
        raw_name: &str,
        color: TagColor,
    ) -> Option<String> {
        let name = normalize_tag(raw_name)?;
        self.tags.entry(name.clone()).or_insert(color);
        let key = session.storage_key();
        let entry = self.sessions.entry(key).or_default();
        if !entry.tags.contains(&name) {
            entry.tags.push(name.clone());
            entry.tags.sort();
        }
        session.set_tags(entry.tags.clone());
        Some(name)
    }

    /// Toggle an existing tag on/off for `session`. Returns `true` if now assigned.
    pub fn toggle_tag(&mut self, session: &mut Session, name: &str) -> bool {
        let key = session.storage_key();
        let entry = self.sessions.entry(key.clone()).or_default();
        let assigned = if let Some(pos) = entry.tags.iter().position(|t| t == name) {
            entry.tags.remove(pos);
            false
        } else {
            entry.tags.push(name.to_string());
            entry.tags.sort();
            true
        };
        let updated_tags = entry.tags.clone();
        if entry.is_empty() {
            self.sessions.remove(&key);
        }
        session.set_tags(updated_tags);
        assigned
    }

    /// Cycle a tag's color in the global tag registry.
    pub fn step_tag_color(&mut self, name: &str, delta: isize) -> TagColor {
        let next = self.tag_color(name).step(delta);
        self.tags.insert(name.to_string(), next);
        next
    }

    /// Delete a tag from the global registry and strip it from all sessions.
    pub fn delete_tag(&mut self, sessions: &mut [Session], name: &str) {
        self.tags.remove(name);
        self.sessions.retain(|_, meta| {
            meta.tags.retain(|t| t != name);
            !meta.is_empty()
        });
        for s in sessions {
            if s.tags.iter().any(|t| t == name) {
                let updated: Vec<String> =
                    s.tags.iter().filter(|t| t.as_str() != name).cloned().collect();
                s.set_tags(updated);
            }
        }
    }

    /// Ensure a group exists in the registry (case-insensitive) and return its canonical name.
    pub fn ensure_group(&mut self, raw_name: &str) -> Option<String> {
        let name = normalize_group(raw_name)?;
        if let Some(existing) = self
            .groups
            .iter()
            .find(|g| g.eq_ignore_ascii_case(&name))
            .cloned()
        {
            return Some(existing);
        }
        self.groups.push(name.clone());
        Some(name)
    }

    /// Create a group (if new) and assign `session` to it.
    pub fn create_and_assign_group(
        &mut self,
        session: &mut Session,
        raw_name: &str,
    ) -> Option<String> {
        let canonical = self.ensure_group(raw_name)?;
        self.set_group(session, Some(&canonical));
        Some(canonical)
    }

    /// Assign or clear a session's group.
    pub fn set_group(&mut self, session: &mut Session, group: Option<&str>) {
        let canonical = group.and_then(|g| self.ensure_group(g));
        let key = session.storage_key();
        let entry = self.sessions.entry(key.clone()).or_default();
        entry.group = canonical.clone();
        if entry.is_empty() {
            self.sessions.remove(&key);
        }
        session.set_group(canonical);
    }

    /// Delete a group from the registry and ungroup any sessions assigned to it.
    pub fn delete_group(&mut self, sessions: &mut [Session], name: &str) {
        self.groups.retain(|g| !g.eq_ignore_ascii_case(name));
        self.sessions.retain(|_, meta| {
            if meta
                .group
                .as_deref()
                .is_some_and(|g| g.eq_ignore_ascii_case(name))
            {
                meta.group = None;
            }
            !meta.is_empty()
        });
        for s in sessions {
            if s.group
                .as_deref()
                .is_some_and(|g| g.eq_ignore_ascii_case(name))
            {
                s.set_group(None);
            }
        }
    }
}

pub fn normalize_group(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let collapsed = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

pub fn normalize_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('#').trim().to_lowercase();
    let cleaned: String = trimmed
        .chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .filter(|c| !c.is_control())
        .collect();
    let collapsed = cleaned.trim_matches('-').to_string();
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Tool;

    fn dummy_session() -> Session {
        Session::new(
            "abc-123".to_string(),
            Tool::Claude,
            "Original auto title".to_string(),
            None,
            None,
            PathBuf::from("/tmp/s.jsonl"),
            Vec::new(),
        )
    }

    #[test]
    fn renames_and_reverts_cleanly() {
        let mut store = MetaStore::default();
        let mut s = dummy_session();

        store.set_alias(&mut s, Some("Custom name".to_string()));
        assert_eq!(s.title, "Custom name");
        assert!(s.is_renamed());

        // Clearing restores original title and prunes empty metadata entry.
        store.set_alias(&mut s, Some("   ".to_string()));
        assert_eq!(s.title, "Original auto title");
        assert!(!s.is_renamed());
        assert!(store.sessions.is_empty());
    }

    #[test]
    fn creates_toggles_and_recolors_tags() {
        let mut store = MetaStore::default();
        let mut s = dummy_session();

        let name = store
            .create_and_assign_tag(&mut s, " #Bug Fix ", TagColor::Red)
            .unwrap();
        assert_eq!(name, "bug-fix");
        assert_eq!(s.tags, vec!["bug-fix"]);
        assert_eq!(store.tag_color("bug-fix"), TagColor::Red);

        let next = store.step_tag_color("bug-fix", 1);
        assert_eq!(next, TagColor::Yellow);

        assert!(!store.toggle_tag(&mut s, "bug-fix"));
        assert!(s.tags.is_empty());
        assert!(store.toggle_tag(&mut s, "bug-fix"));
        assert_eq!(s.tags, vec!["bug-fix"]);

        let mut list = vec![s];
        store.delete_tag(&mut list, "bug-fix");
        assert!(store.tags.is_empty());
        assert!(store.sessions.is_empty());
        assert!(list[0].tags.is_empty());
    }

    #[test]
    fn toggles_star_and_preserves_across_alias_and_tag_edits() {
        let mut store = MetaStore::default();
        let mut s = dummy_session();

        assert!(store.toggle_star(&mut s));
        assert!(s.starred);
        assert!(store.sessions.contains_key(&s.storage_key()));

        // Clearing an alias or deleting a tag must not drop the star metadata.
        store.set_alias(&mut s, Some("Pinned".to_string()));
        store.set_alias(&mut s, None);
        assert!(s.starred);
        assert!(store.sessions.get(&s.storage_key()).unwrap().starred);

        store.create_and_assign_tag(&mut s, "fav", TagColor::Yellow);
        let mut list = vec![s];
        store.delete_tag(&mut list, "fav");
        assert!(store.sessions.get(&list[0].storage_key()).unwrap().starred);

        // Unstarring prunes the now-empty metadata entry.
        assert!(!store.toggle_star(&mut list[0]));
        assert!(!list[0].starred);
        assert!(store.sessions.is_empty());
    }

    #[test]
    fn creates_assigns_and_deletes_groups() {
        let mut store = MetaStore::default();
        let mut s = dummy_session();

        let g = store
            .create_and_assign_group(&mut s, "  Neural   Nine ")
            .unwrap();
        assert_eq!(g, "Neural Nine");
        assert_eq!(s.group.as_deref(), Some("Neural Nine"));
        assert_eq!(store.all_group_names(), vec!["Neural Nine"]);

        // Case-insensitive match reuses canonical name without duplicating.
        let g2 = store
            .create_and_assign_group(&mut s, "neural nine")
            .unwrap();
        assert_eq!(g2, "Neural Nine");
        assert_eq!(store.all_group_names().len(), 1);

        // Clearing group prunes empty SessionMeta while keeping group in registry.
        store.set_group(&mut s, None);
        assert!(s.group.is_none());
        assert!(store.sessions.is_empty());
        assert_eq!(store.all_group_names(), vec!["Neural Nine"]);

        store.set_group(&mut s, Some("Neural Nine"));
        let mut list = vec![s];
        store.delete_group(&mut list, "neural nine");
        assert!(store.groups.is_empty());
        assert!(store.sessions.is_empty());
        assert!(list[0].group.is_none());
    }

    #[test]
    fn keybinds_parse_match_serialize_and_reject_unsafe_keys() {
        assert!(KeySpec::parse("a").is_none());
        assert!(KeySpec::parse("ctrl+c").is_none());
        assert!(KeySpec::from_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)).is_none());

        let alt_b = KeySpec::parse("Alt+B").unwrap();
        assert_eq!(alt_b.to_config_string(), "alt+b");
        assert_eq!(alt_b.display_label(), "Alt+b");
        assert!(alt_b.matches(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)));
        assert!(alt_b.matches(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::ALT)));

        let shift_tab = KeySpec::parse("shift+tab").unwrap();
        assert_eq!(shift_tab.display_label(), "⇧Tab");
        assert!(shift_tab.matches(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)));
        assert!(shift_tab.matches(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)));

        let ctrl_slash = KeySpec::parse("ctrl+/").unwrap();
        assert!(ctrl_slash.matches(KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL)));
        assert!(ctrl_slash.matches(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL)));

        let mut settings = Settings::default();
        assert!(settings.keybinds.is_default());
        settings.keybinds.set(KeyAction::Groups, alt_b);
        assert_eq!(settings.keybinds.custom_count(), 1);
        assert_eq!(
            settings.keybinds.find_conflict(KeyAction::Star, alt_b),
            Some(KeyAction::Groups)
        );

        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"groups\":\"alt+b\""));
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.keybinds.get(KeyAction::Groups), alt_b);
        assert_eq!(
            decoded.keybinds.get(KeyAction::Star),
            KeyAction::Star.default_key()
        );

        // Resetting back to default clears overrides cleanly.
        settings.keybinds.reset(KeyAction::Groups);
        assert!(settings.keybinds.is_default());
    }
}
