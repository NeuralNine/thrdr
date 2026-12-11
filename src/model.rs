use std::fmt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use clap::ValueEnum;

/// Supported coding-agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Tool {
    Claude,
    Codex,
    Agy,
    Omp,
}

impl Tool {
    pub fn next_filter(current: Option<Tool>) -> Option<Tool> {
        match current {
            None => Some(Tool::Claude),
            Some(Tool::Claude) => Some(Tool::Codex),
            Some(Tool::Codex) => Some(Tool::Agy),
            Some(Tool::Agy) => Some(Tool::Omp),
            Some(Tool::Omp) => None,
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
    pub tool: Tool,
    pub title: String,
    pub title_lc: String,
    pub cwd: Option<String>,
    pub cwd_lc: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub path: PathBuf,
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
            tool,
            title,
            title_lc,
            cwd,
            cwd_lc,
            updated_at,
            path,
            messages,
            searchable_lc,
        }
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

    pub fn short_cwd(&self, home: Option<&Path>) -> String {
        let Some(cwd) = &self.cwd else {
            return "-".to_string();
        };
        shorten_path(cwd, home)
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
