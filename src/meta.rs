use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ratatui::style::Color;
use serde::{Deserialize, Serialize};

use crate::model::{Session, Tool};
use crate::search::TimeRange;

fn default_true() -> bool {
    true
}

fn is_false(b: &bool) -> bool {
    !*b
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            show_subagents: false,
            default_tool: None,
            default_time_range: TimeRange::All,
            show_resume_cmd: true,
            pin_starred: true,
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
}
