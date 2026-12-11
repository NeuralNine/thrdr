use std::fmt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Supported coding-agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    Claude,
    Codex,
    Agy,
    Omp,
}

impl Tool {
    pub const ALL: [Tool; 4] = [Tool::Claude, Tool::Codex, Tool::Agy, Tool::Omp];

    pub fn next_filter(current: Option<Tool>) -> Option<Tool> {
        match current {
            None => Some(Tool::Claude),
            Some(Tool::Claude) => Some(Tool::Codex),
            Some(Tool::Codex) => Some(Tool::Agy),
            Some(Tool::Agy) => Some(Tool::Omp),
            Some(Tool::Omp) => None,
        }
    }

    pub fn prev_filter(current: Option<Tool>) -> Option<Tool> {
        match current {
            None => Some(Tool::Omp),
            Some(Tool::Omp) => Some(Tool::Agy),
            Some(Tool::Agy) => Some(Tool::Codex),
            Some(Tool::Codex) => Some(Tool::Claude),
            Some(Tool::Claude) => None,
        }
    }
}

impl fmt::Display for Tool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Tool::Claude => "claude",
            Tool::Codex => "codex",
            Tool::Agy => "agy",
            Tool::Omp => "omp",
        };
        f.pad(name)
    }
}

/// A single chat turn stored in memory for both search and instant preview rendering.
#[derive(Debug, Clone)]
pub struct PreviewMessage {
    pub is_user: bool,
    pub text: String,
}

/// A single local session discovered on disk.
/// Pre-lowercased fields avoid re-allocating megabytes on every search keystroke.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub id_lc: String,
    pub parent_id: Option<String>,
    pub tool: Tool,
    pub original_title: String,
    pub title: String,
    pub title_lc: String,
    pub tags: Vec<String>,
    pub tags_lc: Vec<String>,
    pub group: Option<String>,
    pub group_lc: String,
    pub starred: bool,
    pub cwd: Option<String>,
    pub cwd_lc: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub path: PathBuf,
    pub imported_transcript: Option<PathBuf>,
    pub messages: Vec<PreviewMessage>,
    pub searchable_lc: String,
}

impl Session {
    pub fn new(
        id: String,
        tool: Tool,
        title: String,
        cwd: Option<String>,
        updated_at: Option<DateTime<Utc>>,
        path: PathBuf,
        messages: Vec<PreviewMessage>,
    ) -> Self {
        let id_lc = id.to_lowercase();
        let title_lc = title.to_lowercase();
        let cwd_lc = cwd.as_deref().unwrap_or("").to_lowercase();

        let total_len: usize = messages.iter().map(|m| m.text.len() + 1).sum();
        let mut searchable_lc = String::with_capacity(total_len);
        for (i, msg) in messages.iter().enumerate() {
            if i > 0 {
                searchable_lc.push('\n');
            }
            searchable_lc.push_str(&msg.text.to_lowercase());
        }

        Self {
            id,
            id_lc,
            parent_id: None,
            tool,
            original_title: title.clone(),
            title,
            title_lc,
            tags: Vec::new(),
            tags_lc: Vec::new(),
            group: None,
            group_lc: String::new(),
            starred: false,
            cwd,
            cwd_lc,
            updated_at,
            path,
            imported_transcript: None,
            messages,
            searchable_lc,
        }
    }

    pub fn with_parent(mut self, parent_id: Option<String>) -> Self {
        self.parent_id = parent_id;
        self
    }

    pub fn with_imported_transcript(mut self, path: Option<PathBuf>) -> Self {
        self.imported_transcript = path;
        self
    }

    pub fn is_subagent(&self) -> bool {
        self.parent_id.is_some()
    }

    pub fn is_imported(&self) -> bool {
        self.imported_transcript.is_some()
    }

    /// Stable key used in `thrdr`'s local metadata store.
    pub fn storage_key(&self) -> String {
        format!("{}:{}", self.tool, self.id)
    }

    pub fn is_renamed(&self) -> bool {
        self.title != self.original_title
    }

    pub fn set_alias(&mut self, alias: Option<String>) {
        self.title = alias.unwrap_or_else(|| self.original_title.clone());
        self.title_lc = self.title.to_lowercase();
    }

    pub fn set_tags(&mut self, tags: Vec<String>) {
        self.tags_lc = tags.iter().map(|t| t.to_lowercase()).collect();
        self.tags = tags;
    }

    pub fn set_group(&mut self, group: Option<String>) {
        self.group_lc = group.as_deref().unwrap_or("").to_lowercase();
        self.group = group;
    }

    pub fn set_starred(&mut self, starred: bool) {
        self.starred = starred;
    }

    pub fn display_date(&self) -> String {
        match self.updated_at {
            Some(dt) => dt
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            None => "---- -- -- --:--".to_string(),
        }
    }

    /// Compact human-friendly timestamp for the session list (`14m`, `3h`, `Nov 23`).
    pub fn relative_date(&self) -> String {
        let Some(dt) = self.updated_at else {
            return "-".to_string();
        };
        let now = Utc::now();
        let secs = (now - dt).num_seconds();
        if secs < 0 {
            return dt.with_timezone(&Local).format("%b %d").to_string();
        }
        if secs < 60 {
            return "now".to_string();
        }
        if secs < 3600 {
            return format!("{}m", secs / 60);
        }
        if secs < 86_400 {
            return format!("{}h", secs / 3600);
        }
        if secs < 86_400 * 7 {
            return format!("{}d", secs / 86_400);
        }
        let local = dt.with_timezone(&Local);
        let now_local = now.with_timezone(&Local);
        if local.format("%Y").to_string() == now_local.format("%Y").to_string() {
            local.format("%b %d").to_string()
        } else {
            local.format("%b %Y").to_string()
        }
    }

    pub fn short_cwd(&self, home: Option<&Path>) -> String {
        let Some(cwd) = &self.cwd else {
            return "-".to_string();
        };
        shorten_path(cwd, home)
    }

    /// Short folder name for tight session rows (e.g. `thrdr` or `~`).
    pub fn compact_cwd(&self, home: Option<&Path>) -> String {
        let Some(cwd) = &self.cwd else {
            return "-".to_string();
        };
        let short = shorten_path(cwd, home);
        if short == "~" || short == "/" {
            return short;
        }
        let parts: Vec<&str> = short.split('/').filter(|p| !p.is_empty()).collect();
        match parts.as_slice() {
            [] => short,
            [only] => (*only).to_string(),
            [.., prev, last] if prev != &"~" && prev.len() + last.len() < 26 => {
                format!("{prev}/{last}")
            }
            [.., last] => (*last).to_string(),
        }
    }
}

pub fn shorten_path(path: &str, home: Option<&Path>) -> String {
    if let Some(home_dir) = home {
        let home_str = home_dir.to_string_lossy();
        if let Some(rest) = path.strip_prefix(home_str.as_ref()) {
            return if rest.is_empty() {
                "~".to_string()
            } else {
                format!("~{rest}")
            };
        }
    }
    path.to_string()
}
