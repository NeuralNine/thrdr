use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};
use crossterm::cursor;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState,
};
use ratatui::{Frame, Terminal};

use crate::discover;
use crate::meta::{
    KeyAction, KeySpec, MetaStore, Settings, TagColor, normalize_group, normalize_tag,
};
use crate::model::{PreviewMessage, Session, Tool, shorten_path};
use crate::resume::{self, LaunchAction};
use crate::search::{self, Filters, MatchLoc, ParsedQuery, SearchHit};
use crate::transfer::{self, ImportMode};

/// Configuration passed into `tui::run`.
pub struct RunOptions {
    pub sessions: Vec<Session>,
    pub home: PathBuf,
    pub initial_query: String,
    pub initial_tool: Option<Tool>,
    pub initial_tag: Option<String>,
    pub initial_group: Option<String>,
    pub initial_starred: bool,
    pub meta: MetaStore,
    pub meta_path: PathBuf,
    pub settings: Settings,
    pub settings_path: PathBuf,
}

const SETTINGS_COUNT: usize = 6;

// Semantic ANSI palette so thrdr automatically inherits the user's terminal color scheme
// (One Dark, Catppuccin, Gruvbox, Nord, etc.), with subtle grayscale surfaces.
const COL_BORDER: Color = Color::Indexed(239);
const COL_BORDER_FOCUS: Color = Color::Cyan;
const COL_DIM: Color = Color::DarkGray;
const COL_MUTED: Color = Color::Gray;
const COL_SEL_BG: Color = Color::Indexed(236);
const COL_CODE_BG: Color = Color::Indexed(235);
const COL_CODE_FG: Color = Color::Gray;
const COL_HEADING: Color = Color::Blue;
const COL_QUOTE: Color = Color::DarkGray;
const COL_ACCENT: Color = Color::Cyan;
const COL_STAR: Color = Color::Yellow;
const COL_MATCH_BG: Color = Color::Red;
const COL_USER: Color = Color::Cyan;
const COL_ASSISTANT: Color = Color::Green;
const COL_BAR_BG: Color = Color::Indexed(235);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Sessions,
    SelectMode,
    Folders,
    PreviewSearch,
    RenameModal,
    TagModal,
    GroupModal,
    SettingsModal,
    KeybindsModal,
    ExportModal,
    ImportModal,
    OpenWithModal,
    HelpModal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TagModalItem {
    Create(String),
    Existing(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GroupModalItem {
    Create(String),
    Existing(String),
    Ungrouped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    RoleUser,
    RoleAssistant,
    Heading,
    CodeFence,
    Code,
    Quote,
    Text,
    Blank,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineKind {
    Normal,
    Bold,
    Code,
}

struct PreviewRow {
    kind: RowKind,
    text: String,
    loc: Option<MatchLoc>,
}

/// Pre-wrapped visual rows for one session at a specific pane width.
/// Row index `i` maps 1:1 to terminal row `i` so search jump scrolling stays exact.
struct WrappedPreview {
    session_idx: usize,
    width: usize,
    rows: Vec<PreviewRow>,
}

impl WrappedPreview {
    fn build(session_idx: usize, messages: &[PreviewMessage], width: usize) -> Self {
        let wrap_w = width.max(10);
        let mut rows = Vec::new();

        for (msg_idx, msg) in messages.iter().enumerate() {
            let (kind, label) = if msg.is_user {
                (RowKind::RoleUser, "you")
            } else {
                (RowKind::RoleAssistant, "assistant")
            };
            rows.push(PreviewRow {
                kind,
                text: label.to_string(),
                loc: None,
            });

            let mut in_code_block = false;
            for (line_idx, orig_line) in msg.text.lines().enumerate() {
                let loc = Some(MatchLoc { msg_idx, line_idx });
                let trimmed = orig_line.trim_start();

                if let Some(rest) = trimmed.strip_prefix("```") {
                    in_code_block = !in_code_block;
                    let lang = rest.trim();
                    let label = if in_code_block && !lang.is_empty() {
                        format!(" {lang} ")
                    } else {
                        String::new()
                    };
                    rows.push(PreviewRow {
                        kind: RowKind::CodeFence,
                        text: label,
                        loc,
                    });
                    continue;
                }

                let clean = orig_line.replace('\t', "  ");
                if in_code_block {
                    for chunk in wrap_text(&clean, wrap_w.saturating_sub(2).max(8)) {
                        rows.push(PreviewRow {
                            kind: RowKind::Code,
                            text: chunk,
                            loc,
                        });
                    }
                    continue;
                }

                if trimmed.is_empty() {
                    rows.push(PreviewRow {
                        kind: RowKind::Blank,
                        text: String::new(),
                        loc,
                    });
                    continue;
                }

                // Markdown heading (# .. ####)
                if let Some(heading) = strip_heading_prefix(trimmed) {
                    for chunk in wrap_text(heading, wrap_w) {
                        rows.push(PreviewRow {
                            kind: RowKind::Heading,
                            text: chunk,
                            loc,
                        });
                    }
                    continue;
                }

                // Blockquote (> ...)
                if let Some(quote) = trimmed.strip_prefix("> ") {
                    for chunk in wrap_text(quote, wrap_w.saturating_sub(2).max(8)) {
                        rows.push(PreviewRow {
                            kind: RowKind::Quote,
                            text: chunk,
                            loc,
                        });
                    }
                    continue;
                }

                // Unordered list bullet (- / *)
                let display_line = if let Some(rest) = trimmed.strip_prefix("- ") {
                    let indent = clean.len() - trimmed.len();
                    format!("{}• {rest}", " ".repeat(indent))
                } else if let Some(rest) = trimmed.strip_prefix("* ") {
                    let indent = clean.len() - trimmed.len();
                    format!("{}• {rest}", " ".repeat(indent))
                } else {
                    clean
                };

                for chunk in wrap_text(&display_line, wrap_w) {
                    rows.push(PreviewRow {
                        kind: RowKind::Text,
                        text: chunk,
                        loc,
                    });
                }
            }

            rows.push(PreviewRow {
                kind: RowKind::Blank,
                text: String::new(),
                loc: None,
            });
        }

        Self {
            session_idx,
            width: wrap_w,
            rows,
        }
    }

    /// Find the exact visual row for `target_loc` (the line shown on the left),
    /// preferring the wrapped sub-row containing the full plain phrase, full expression, or longest atom.
    fn find_row_for_loc(&self, target_loc: MatchLoc, query: &ParsedQuery) -> Option<usize> {
        let mut first_row = None;
        let mut expr_row = None;
        let mut best_atom_row: Option<(usize, usize)> = None;

        for (row_idx, row) in self.rows.iter().enumerate() {
            if row.loc != Some(target_loc) {
                if first_row.is_some() {
                    break;
                }
                continue;
            }
            first_row.get_or_insert(row_idx);
            let lc = row.text.to_lowercase();
            if query.matches_full_phrase(&lc) {
                return Some(row_idx);
            }
            if expr_row.is_none() && query.matches_expr(&lc) {
                expr_row = Some(row_idx);
            }
            if let Some(len) = query
                .atoms
                .iter()
                .filter(|a| lc.contains(a.text_lc.as_str()))
                .map(|a| a.text_lc.len())
                .max()
                && best_atom_row.is_none_or(|(best_len, _)| len > best_len)
            {
                best_atom_row = Some((len, row_idx));
            }
        }
        expr_row
            .or_else(|| best_atom_row.map(|(_, row_idx)| row_idx))
            .or(first_row)
    }

    /// Collect every visual row matching an in-session search query.
    fn find_all_rows(&self, query: &ParsedQuery) -> Vec<usize> {
        if query.is_empty() {
            return Vec::new();
        }
        let mut exact = Vec::new();
        let mut fallback = Vec::new();
        for (row_idx, row) in self.rows.iter().enumerate() {
            if !matches!(
                row.kind,
                RowKind::Text | RowKind::Heading | RowKind::Code | RowKind::Quote
            ) {
                continue;
            }
            let lc = row.text.to_lowercase();
            if query.matches_expr(&lc) {
                exact.push(row_idx);
            } else if query.matches_any_atom(&lc) {
                fallback.push(row_idx);
            }
        }
        if !exact.is_empty() { exact } else { fallback }
    }
}

fn strip_heading_prefix(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(title) = rest.strip_prefix(' ') {
            let t = title.trim();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

/// Word-wrap a single line into visual chunks of at most `width` characters.
fn wrap_text(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    if line.len() <= width {
        return vec![line.to_string()];
    }
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= width {
        return vec![line.to_string()];
    }

    let mut out = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let remaining = chars.len() - start;
        if remaining <= width {
            out.push(chars[start..].iter().collect());
            break;
        }
        let end = start + width;
        let break_at = chars[start..end]
            .iter()
            .rposition(|c| c.is_whitespace())
            .filter(|&pos| pos > 0)
            .map(|pos| start + pos);

        match break_at {
            Some(pos) => {
                out.push(chars[start..pos].iter().collect());
                start = pos + 1;
            }
            None => {
                out.push(chars[start..end].iter().collect());
                start = end;
            }
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
struct TextInput {
    value: String,
    cursor: usize,
}

impl TextInput {
    fn set(&mut self, text: String) {
        self.cursor = text.chars().count();
        self.value = text;
    }

    fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    fn as_str(&self) -> &str {
        &self.value
    }

    fn char_len(&self) -> usize {
        self.value.chars().count()
    }

    fn cursor_at_end(&self) -> bool {
        self.cursor >= self.char_len()
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map_or(self.value.len(), |(b, _)| b)
    }

    fn insert(&mut self, c: char) {
        let b = self.byte_index(self.cursor);
        self.value.insert(b, c);
        self.cursor += 1;
    }

    fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let end = self.byte_index(self.cursor);
        let start = self.byte_index(self.cursor - 1);
        self.value.replace_range(start..end, "");
        self.cursor -= 1;
        true
    }

    fn delete(&mut self) -> bool {
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.value.replace_range(start..end, "");
        true
    }

    fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn move_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.char_len());
    }

    fn move_home(&mut self) {
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.cursor = self.char_len();
    }

    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    fn prev_word_boundary(&self) -> usize {
        let chars: Vec<char> = self.value.chars().collect();
        let mut pos = self.cursor.min(chars.len());
        while pos > 0 && chars[pos - 1].is_whitespace() {
            pos -= 1;
        }
        if pos > 0 {
            let word = Self::is_word_char(chars[pos - 1]);
            while pos > 0
                && !chars[pos - 1].is_whitespace()
                && Self::is_word_char(chars[pos - 1]) == word
            {
                pos -= 1;
            }
        }
        pos
    }

    fn next_word_boundary(&self) -> usize {
        let chars: Vec<char> = self.value.chars().collect();
        let len = chars.len();
        let mut pos = self.cursor.min(len);
        while pos < len && chars[pos].is_whitespace() {
            pos += 1;
        }
        if pos < len {
            let word = Self::is_word_char(chars[pos]);
            while pos < len && !chars[pos].is_whitespace() && Self::is_word_char(chars[pos]) == word
            {
                pos += 1;
            }
        }
        pos
    }

    fn move_word_left(&mut self) {
        self.cursor = self.prev_word_boundary();
    }

    fn move_word_right(&mut self) {
        self.cursor = self.next_word_boundary();
    }

    fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let start_char = self.prev_word_boundary();
        let start = self.byte_index(start_char);
        let end = self.byte_index(self.cursor);
        self.value.replace_range(start..end, "");
        self.cursor = start_char;
        true
    }

    fn delete_word_forward(&mut self) -> bool {
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let end_char = self.next_word_boundary();
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(end_char);
        self.value.replace_range(start..end, "");
        true
    }

    fn handle_edit_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) -> bool {
        self.handle_edit_key_mode(key, ctrl, alt, true)
    }

    fn handle_inline_edit_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) -> bool {
        self.handle_edit_key_mode(key, ctrl, alt, false)
    }

    fn handle_edit_key_mode(
        &mut self,
        key: KeyEvent,
        ctrl: bool,
        alt: bool,
        allow_emacs_ctrl: bool,
    ) -> bool {
        match key.code {
            KeyCode::Left if ctrl || (allow_emacs_ctrl && alt) => {
                self.move_word_left();
                false
            }
            KeyCode::Right if ctrl || (allow_emacs_ctrl && alt) => {
                self.move_word_right();
                false
            }
            KeyCode::Left if !alt => {
                self.move_left();
                false
            }
            KeyCode::Right if !alt => {
                self.move_right();
                false
            }
            KeyCode::Home => {
                self.move_home();
                false
            }
            KeyCode::End => {
                self.move_end();
                false
            }
            KeyCode::Char('a') if allow_emacs_ctrl && ctrl => {
                self.move_home();
                false
            }
            KeyCode::Char('e') if allow_emacs_ctrl && ctrl => {
                self.move_end();
                false
            }
            KeyCode::Char('b') if allow_emacs_ctrl && ctrl => {
                self.move_left();
                false
            }
            KeyCode::Char('f') if allow_emacs_ctrl && ctrl => {
                self.move_right();
                false
            }
            KeyCode::Char('w') if allow_emacs_ctrl && ctrl => {
                let changed = !self.is_empty();
                self.clear();
                changed
            }
            KeyCode::Char('u') if ctrl => {
                let changed = !self.is_empty();
                self.clear();
                changed
            }
            KeyCode::Backspace if ctrl || alt => self.delete_word_back(),
            KeyCode::Delete if ctrl || alt => self.delete_word_forward(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert(c);
                true
            }
            _ => false,
        }
    }

    fn render_spans(&self, max_cols: usize, placeholder: &str) -> Vec<Span<'static>> {
        self.render_spans_with(max_cols, placeholder, Style::default().fg(Color::White))
    }

    fn render_spans_with(
        &self,
        max_cols: usize,
        placeholder: &str,
        text_style: Style,
    ) -> Vec<Span<'static>> {
        let cursor_style = Style::default().fg(Color::Black).bg(COL_ACCENT);
        if self.is_empty() {
            let mut spans = vec![Span::styled(" ", cursor_style)];
            if !placeholder.is_empty() {
                let mut ph_style = Style::default().fg(COL_DIM);
                if let Some(bg) = text_style.bg {
                    ph_style = ph_style.bg(bg);
                }
                spans.push(Span::styled(
                    truncate_width(placeholder, max_cols.saturating_sub(1)),
                    ph_style,
                ));
            }
            return spans;
        }

        let chars: Vec<char> = self.value.chars().collect();
        let cursor = self.cursor.min(chars.len());
        let mut buf = [0u8; 4];
        let widths: Vec<usize> = chars
            .iter()
            .map(|c| display_width(c.encode_utf8(&mut buf)))
            .collect();

        // Reserve space for the cursor cell (the char under cursor, or trailing space at EOL).
        let cursor_w = widths.get(cursor).copied().unwrap_or(1);
        let text_budget = max_cols.max(cursor_w);

        let mut start = 0usize;
        let mut before_w: usize = widths[..cursor].iter().sum();
        while start < cursor && before_w + cursor_w > text_budget {
            before_w = before_w.saturating_sub(widths[start]);
            start += 1;
        }
        let mut end = (cursor + 1).min(chars.len());
        let mut used = before_w + cursor_w;
        while end < chars.len() && used + widths[end] <= text_budget {
            used += widths[end];
            end += 1;
        }
        while start > 0 && used + widths[start - 1] <= text_budget {
            start -= 1;
            used += widths[start];
        }

        let before: String = chars[start..cursor].iter().collect();
        let mut spans = Vec::with_capacity(3);
        if !before.is_empty() {
            spans.push(Span::styled(before, text_style));
        }
        if let Some(&ch) = chars.get(cursor) {
            spans.push(Span::styled(ch.to_string(), cursor_style));
            let after: String = chars[cursor + 1..end].iter().collect();
            if !after.is_empty() {
                spans.push(Span::styled(after, text_style));
            }
        } else {
            spans.push(Span::styled(" ", cursor_style));
        }
        spans
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerKind {
    Parent,
    Dir,
    Zip,
}

/// One row of the import modal's file chooser.
#[derive(Debug, Clone)]
struct PickerEntry {
    kind: PickerKind,
    name: String,
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
}

/// Resolves `.` and `..` without touching the filesystem, so symlinked folders keep their path.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Splits the import input into the folder to list and the name filter typed after the last `/`.
/// Relative input resolves against `home`, where the chooser starts.
fn split_picker_input(raw: &str, home: &Path) -> (PathBuf, String) {
    let input = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    let (dir_part, filter) = match input.rfind('/') {
        Some(i) => (&input[..=i], &input[i + 1..]),
        None if input == "~" => ("~", ""),
        None => ("", input),
    };
    let dir = transfer::expand_tilde_str(dir_part, home);
    let dir = if dir.is_absolute() {
        dir
    } else {
        home.join(dir)
    };
    (normalize_lexical(&dir), filter.to_string())
}

/// Formats a folder as chooser input: `~/…/` under home, otherwise absolute, always ending in `/`.
fn picker_dir_input(dir: &Path, home: &Path) -> String {
    let mut s = match dir.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.to_string_lossy()),
        Err(_) => dir.to_string_lossy().into_owned(),
    };
    if !s.ends_with('/') {
        s.push('/');
    }
    s
}

/// Lists `..`, then `.zip` files (newest first), then subfolders of `dir` whose name contains
/// `filter`, ignoring case. Hidden entries only show once the filter starts with `.`.
fn list_picker_entries(dir: &Path, filter: &str) -> io::Result<Vec<PickerEntry>> {
    let needle = filter.to_lowercase();
    let show_hidden = filter.starts_with('.');
    let mut dirs = Vec::new();
    let mut zips = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if (name.starts_with('.') && !show_hidden) || !name.to_lowercase().contains(&needle) {
            continue;
        }
        let path = entry.path();
        // Follows symlinks, so a linked folder or archive is listed like the real thing.
        let Ok(md) = fs::metadata(&path) else {
            continue;
        };
        let is_zip = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
        if md.is_dir() {
            dirs.push(PickerEntry {
                kind: PickerKind::Dir,
                name,
                path,
                size: 0,
                modified: None,
            });
        } else if md.is_file() && is_zip {
            zips.push(PickerEntry {
                kind: PickerKind::Zip,
                name,
                path,
                size: md.len(),
                modified: md.modified().ok(),
            });
        }
    }
    zips.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.cmp(&b.name))
    });
    dirs.sort_by_key(|e| e.name.to_lowercase());

    let mut out = Vec::with_capacity(dirs.len() + zips.len() + 1);
    if filter.is_empty()
        && let Some(parent) = dir.parent()
    {
        out.push(PickerEntry {
            kind: PickerKind::Parent,
            name: "..".to_string(),
            path: parent.to_path_buf(),
            size: 0,
            modified: None,
        });
    }
    out.extend(zips);
    out.extend(dirs);
    Ok(out)
}

struct App {
    sessions: Vec<Session>,
    subagents_loaded: bool,
    subagent_rx: Option<Receiver<Vec<Session>>>,
    home: PathBuf,
    meta: MetaStore,
    meta_path: PathBuf,
    settings: Settings,
    settings_path: PathBuf,
    settings_selected: usize,
    keybinds_selected: usize,
    keybinds_scroll: usize,
    keybinds_capturing: bool,
    keybinds_error: Option<String>,
    query: TextInput,
    filters: Filters,
    hits: Vec<SearchHit>,
    selected: usize,
    list_scroll: usize,
    focus: Focus,
    show_folders: bool,
    folders: Vec<(Option<String>, usize)>,
    folder_state: ListState,
    wrapped_preview: Option<WrappedPreview>,
    preview_scroll: usize,
    needs_scroll_to_match: bool,
    preview_query: TextInput,
    preview_matches: Vec<usize>,
    preview_match_idx: usize,
    rename_input: TextInput,
    tag_input: TextInput,
    tag_selected: usize,
    tag_scroll: usize,
    new_tag_color: TagColor,
    group_input: TextInput,
    group_selected: usize,
    group_scroll: usize,
    marked: HashSet<String>,
    export_input: TextInput,
    export_targets: Vec<usize>,
    export_error: Option<String>,
    import_input: TextInput,
    import_mode: ImportMode,
    import_error: Option<String>,
    import_entries: Vec<PickerEntry>,
    import_selected: usize,
    import_scroll: usize,
    import_list_error: Option<String>,
    available_tools: Vec<Tool>,
    open_with_tools: Vec<Tool>,
    open_with_selected: usize,
    help_scroll: usize,
    status_msg: Option<(String, bool)>,
}

impl App {
    fn new(opts: RunOptions) -> Self {
        let include_subagents = opts.settings.show_subagents;
        let folders = build_folder_list(
            &opts.sessions,
            include_subagents,
            opts.initial_group.as_deref(),
        );
        let filters = Filters {
            tool: opts.initial_tool,
            time_range: opts.settings.default_time_range,
            tag: opts.initial_tag,
            group: opts.initial_group,
            starred_only: opts.initial_starred,
            pin_starred: opts.settings.pin_starred,
            include_subagents,
            ..Filters::default()
        };
        let new_tag_color = TagColor::ALL[opts.meta.tags.len() % TagColor::ALL.len()];

        let mut query = TextInput::default();
        if !opts.initial_query.is_empty() {
            query.set(opts.initial_query);
        }

        let mut app = Self {
            sessions: opts.sessions,
            subagents_loaded: include_subagents,
            subagent_rx: None,
            home: opts.home,
            meta: opts.meta,
            meta_path: opts.meta_path,
            settings: opts.settings,
            settings_path: opts.settings_path,
            settings_selected: 0,
            keybinds_selected: 0,
            keybinds_scroll: 0,
            keybinds_capturing: false,
            keybinds_error: None,
            query,
            filters,
            hits: Vec::new(),
            selected: 0,
            list_scroll: 0,
            focus: Focus::Sessions,
            show_folders: false,
            folders,
            folder_state: ListState::default().with_selected(Some(0)),
            wrapped_preview: None,
            preview_scroll: 0,
            needs_scroll_to_match: true,
            preview_query: TextInput::default(),
            preview_matches: Vec::new(),
            preview_match_idx: 0,
            rename_input: TextInput::default(),
            tag_input: TextInput::default(),
            tag_selected: 0,
            tag_scroll: 0,
            new_tag_color,
            group_input: TextInput::default(),
            group_selected: 0,
            group_scroll: 0,
            marked: HashSet::new(),
            export_input: TextInput::default(),
            export_targets: Vec::new(),
            export_error: None,
            import_input: TextInput::default(),
            import_mode: ImportMode::Native,
            import_error: None,
            import_entries: Vec::new(),
            import_selected: 0,
            import_scroll: 0,
            import_list_error: None,
            available_tools: resume::available_tools(),
            open_with_tools: Vec::new(),
            open_with_selected: 0,
            help_scroll: 0,
            status_msg: None,
        };
        app.refresh_hits();
        app
    }

    fn parsed_query(&self) -> ParsedQuery {
        ParsedQuery::parse(self.query.as_str())
    }

    fn parsed_preview_query(&self) -> ParsedQuery {
        ParsedQuery::parse(self.preview_query.as_str())
    }

    fn save_meta(&self) {
        let _ = self.meta.save(&self.meta_path);
    }

    fn save_settings(&self) {
        let _ = self.settings.save(&self.settings_path);
    }

    fn visible_total_sessions(&self) -> usize {
        self.count_sessions_in_group(self.filters.group.as_deref())
    }

    fn count_sessions_in_group(&self, group: Option<&str>) -> usize {
        self.sessions
            .iter()
            .filter(|s| {
                (self.filters.include_subagents || !s.is_subagent())
                    && match group {
                        Some(target) => s
                            .group
                            .as_deref()
                            .is_some_and(|g| g.eq_ignore_ascii_case(target)),
                        None => true,
                    }
            })
            .count()
    }

    fn rebuild_folders(&mut self) {
        self.folders = build_folder_list(
            &self.sessions,
            self.filters.include_subagents,
            self.filters.group.as_deref(),
        );
        if let Some(active_cwd) = &self.filters.cwd {
            if let Some(pos) = self
                .folders
                .iter()
                .position(|(cwd, _)| cwd.as_deref() == Some(active_cwd.as_str()))
            {
                self.folder_state.select(Some(pos));
            } else {
                self.filters.cwd = None;
                self.folder_state.select(Some(0));
            }
        } else {
            self.folder_state.select(Some(0));
        }
    }

    fn group_tabs(&self) -> Vec<Option<String>> {
        let mut tabs: Vec<Option<String>> = vec![None];
        for g in self.meta.all_group_names() {
            tabs.push(Some(g));
        }
        if let Some(active) = &self.filters.group
            && !tabs
                .iter()
                .flatten()
                .any(|g| g.eq_ignore_ascii_case(active))
        {
            tabs.push(Some(active.clone()));
        }
        tabs
    }

    fn has_group_tabs(&self) -> bool {
        self.group_tabs().len() > 1
    }

    fn select_group_tab(&mut self, group: Option<String>) {
        self.filters.group = group;
        self.rebuild_folders();
        self.refresh_hits();
    }

    fn step_group_tab(&mut self, delta: isize) {
        let tabs = self.group_tabs();
        if tabs.len() <= 1 {
            return;
        }
        let cur = match &self.filters.group {
            None => 0,
            Some(active) => tabs
                .iter()
                .position(|t| t.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(active)))
                .unwrap_or(0),
        };
        let next = (cur as isize + delta).rem_euclid(tabs.len() as isize) as usize;
        self.select_group_tab(tabs[next].clone());
    }

    fn jump_group_tab(&mut self, one_based: usize) {
        let tabs = self.group_tabs();
        if tabs.len() <= 1 || one_based == 0 || one_based > tabs.len() {
            return;
        }
        self.select_group_tab(tabs[one_based - 1].clone());
    }

    fn toggle_subagents(&mut self) {
        let keep_key = self
            .selected_session_idx()
            .map(|i| self.sessions[i].storage_key());
        self.settings.show_subagents = !self.settings.show_subagents;
        self.filters.include_subagents = self.settings.show_subagents;
        self.save_settings();

        if self.settings.show_subagents && !self.subagents_loaded && self.subagent_rx.is_none() {
            // Load subagents on a background thread so the TUI never freezes.
            let home = self.home.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let extra = discover::load_subagents(&home);
                let _ = tx.send(extra);
            });
            self.subagent_rx = Some(rx);
            return;
        }

        self.rebuild_folders();
        self.hits = search::search(&self.sessions, self.query.as_str(), &self.filters);
        self.selected = keep_key
            .and_then(|k| {
                self.hits
                    .iter()
                    .position(|h| self.sessions[h.index].storage_key() == k)
            })
            .unwrap_or(0);
        self.list_scroll = self.list_scroll.min(self.selected);
        self.needs_scroll_to_match = true;
    }

    fn poll_background(&mut self) {
        let Some(rx) = &self.subagent_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(mut extra) => {
                self.subagent_rx = None;
                let keep_key = self
                    .selected_session_idx()
                    .map(|i| self.sessions[i].storage_key());
                self.meta.apply_to_sessions(&mut extra);
                self.sessions.extend(extra);
                self.sessions
                    .sort_by_key(|s| std::cmp::Reverse(s.updated_at));
                self.subagents_loaded = true;
                self.wrapped_preview = None;
                self.rebuild_folders();
                self.hits = search::search(&self.sessions, self.query.as_str(), &self.filters);
                self.selected = keep_key
                    .and_then(|k| {
                        self.hits
                            .iter()
                            .position(|h| self.sessions[h.index].storage_key() == k)
                    })
                    .unwrap_or(0);
                self.list_scroll = self.list_scroll.min(self.selected);
                self.needs_scroll_to_match = true;
            }
            Err(TryRecvError::Disconnected) => {
                self.subagent_rx = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    fn open_settings_modal(&mut self) {
        self.focus = Focus::SettingsModal;
    }

    fn open_open_with_modal(&mut self) {
        let Some(idx) = self.selected_session_idx() else {
            return;
        };
        let orig = self.sessions[idx].tool;
        let mut tools = Vec::with_capacity(self.available_tools.len() + 1);
        tools.push(orig);
        for &tool in &self.available_tools {
            if tool != orig {
                tools.push(tool);
            }
        }
        self.open_with_tools = tools;
        self.open_with_selected = 0;
        self.focus = Focus::OpenWithModal;
    }

    fn move_open_with_selection(&mut self, delta: isize) {
        if self.open_with_tools.is_empty() {
            return;
        }
        let max = (self.open_with_tools.len() - 1) as isize;
        self.open_with_selected = (self.open_with_selected as isize + delta).clamp(0, max) as usize;
    }

    fn move_settings_selection(&mut self, delta: isize) {
        let max = (SETTINGS_COUNT - 1) as isize;
        self.settings_selected = (self.settings_selected as isize + delta).clamp(0, max) as usize;
    }

    fn step_selected_setting(&mut self, delta: isize) {
        match self.settings_selected {
            0 => self.toggle_subagents(),
            1 => {
                self.settings.default_tool = if delta >= 0 {
                    Tool::next_filter(self.settings.default_tool)
                } else {
                    Tool::prev_filter(self.settings.default_tool)
                };
                self.filters.tool = self.settings.default_tool;
                self.save_settings();
                self.refresh_hits();
            }
            2 => {
                self.settings.default_time_range = if delta >= 0 {
                    self.settings.default_time_range.next()
                } else {
                    self.settings.default_time_range.prev()
                };
                self.filters.time_range = self.settings.default_time_range;
                self.save_settings();
                self.refresh_hits();
            }
            3 => {
                self.settings.show_resume_cmd = !self.settings.show_resume_cmd;
                self.save_settings();
            }
            4 => {
                let keep_idx = self.selected_session_idx();
                self.settings.pin_starred = !self.settings.pin_starred;
                self.filters.pin_starred = self.settings.pin_starred;
                self.save_settings();
                if let Some(idx) = keep_idx {
                    self.refresh_hits_keep_selected(idx);
                } else {
                    self.refresh_hits();
                }
            }
            5 if delta >= 0 => self.open_keybinds_modal(),
            _ => {}
        }
    }

    fn open_keybinds_modal(&mut self) {
        self.keybinds_selected = 0;
        self.keybinds_scroll = 0;
        self.keybinds_capturing = false;
        self.keybinds_error = None;
        self.focus = Focus::KeybindsModal;
    }

    fn move_keybinds_selection(&mut self, delta: isize) {
        let max = (KeyAction::ALL.len() - 1) as isize;
        self.keybinds_selected = (self.keybinds_selected as isize + delta).clamp(0, max) as usize;
        self.keybinds_error = None;
    }

    fn toggle_star(&mut self) {
        let Some(idx) = self.selected_session_idx() else {
            return;
        };
        self.meta.toggle_star(&mut self.sessions[idx]);
        self.save_meta();
        self.refresh_hits_keep_selected(idx);
    }

    fn toggle_starred_filter(&mut self) {
        self.filters.starred_only = !self.filters.starred_only;
        self.refresh_hits();
    }

    fn open_help_modal(&mut self) {
        self.help_scroll = 0;
        self.focus = Focus::HelpModal;
    }

    fn refresh_hits(&mut self) {
        self.hits = search::search(&self.sessions, self.query.as_str(), &self.filters);
        self.selected = 0;
        self.list_scroll = 0;
        self.preview_query.clear();
        self.preview_matches.clear();
        self.preview_match_idx = 0;
        self.needs_scroll_to_match = true;
    }

    fn refresh_hits_keep_selected(&mut self, keep_session_idx: usize) {
        self.hits = search::search(&self.sessions, self.query.as_str(), &self.filters);
        if let Some(pos) = self.hits.iter().position(|h| h.index == keep_session_idx) {
            self.selected = pos;
        } else {
            self.selected = self.selected.min(self.hits.len().saturating_sub(1));
            self.preview_query.clear();
            self.preview_matches.clear();
            self.preview_match_idx = 0;
            self.needs_scroll_to_match = true;
        }
        self.list_scroll = self.list_scroll.min(self.selected);
    }

    fn cycle_tag_filter(&mut self) {
        let names = self.meta.all_tag_names();
        if names.is_empty() {
            if self.filters.tag.take().is_some() {
                self.refresh_hits();
            }
            return;
        }
        self.filters.tag = match &self.filters.tag {
            None => Some(names[0].clone()),
            Some(cur) => match names.iter().position(|n| n == cur) {
                Some(idx) if idx + 1 < names.len() => Some(names[idx + 1].clone()),
                _ => None,
            },
        };
        self.refresh_hits();
    }

    fn open_rename_modal(&mut self) {
        if let Some(idx) = self.selected_session_idx() {
            self.rename_input.set(self.sessions[idx].title.clone());
            self.focus = Focus::RenameModal;
        }
    }

    fn open_tag_modal(&mut self) {
        if self.selected_session_idx().is_some() {
            self.tag_input.clear();
            self.tag_selected = 0;
            self.tag_scroll = 0;
            self.new_tag_color = TagColor::ALL[self.meta.tags.len() % TagColor::ALL.len()];
            self.focus = Focus::TagModal;
        }
    }

    fn open_group_modal(&mut self) {
        self.group_input.clear();
        self.group_scroll = 0;
        let current = self
            .selected_session_idx()
            .and_then(|idx| self.sessions[idx].group.as_deref());
        let items = self.group_modal_items();
        self.group_selected = current
            .and_then(|g| {
                items.iter().position(|item| {
                    matches!(item, GroupModalItem::Existing(name) if name.eq_ignore_ascii_case(g))
                })
            })
            .unwrap_or(0);
        self.focus = Focus::GroupModal;
    }

    fn enter_select_mode(&mut self) {
        self.marked.clear();
        self.focus = Focus::SelectMode;
    }

    fn exit_select_mode(&mut self) {
        self.marked.clear();
        self.focus = Focus::Sessions;
    }

    fn toggle_mark_current(&mut self) {
        let Some(idx) = self.selected_session_idx() else {
            return;
        };
        let key = self.sessions[idx].storage_key();
        if !self.marked.remove(&key) {
            self.marked.insert(key);
        }
    }

    fn toggle_mark_all_filtered(&mut self) {
        if self.hits.is_empty() {
            return;
        }
        let all_marked = self
            .hits
            .iter()
            .all(|h| self.marked.contains(&self.sessions[h.index].storage_key()));
        if all_marked {
            for h in &self.hits {
                self.marked.remove(&self.sessions[h.index].storage_key());
            }
        } else {
            for h in &self.hits {
                self.marked.insert(self.sessions[h.index].storage_key());
            }
        }
    }

    fn open_export_modal(&mut self) {
        let targets: Vec<usize> = if !self.marked.is_empty() {
            self.sessions
                .iter()
                .enumerate()
                .filter_map(|(i, s)| self.marked.contains(&s.storage_key()).then_some(i))
                .collect()
        } else if let Some(idx) = self.selected_session_idx() {
            vec![idx]
        } else {
            return;
        };
        self.export_targets = targets;
        self.export_input.set(format!(
            "~/thrdr-export-{}.zip",
            Local::now().format("%Y%m%d-%H%M")
        ));
        self.export_error = None;
        self.focus = Focus::ExportModal;
    }

    fn open_import_modal(&mut self) {
        self.import_input.set("~/".to_string());
        self.import_mode = ImportMode::Native;
        self.import_error = None;
        self.refresh_import_entries();
        self.focus = Focus::ImportModal;
    }

    /// Re-lists the folder the import input points at and selects the best match:
    /// an exact name, else the newest archive, else the first folder.
    fn refresh_import_entries(&mut self) {
        let (dir, filter) = split_picker_input(self.import_input.as_str(), &self.home);
        match list_picker_entries(&dir, &filter) {
            Ok(entries) => {
                self.import_entries = entries;
                self.import_list_error = None;
            }
            Err(err) => {
                self.import_entries.clear();
                self.import_list_error = Some(format!(
                    "cannot read {}: {err}",
                    picker_dir_input(&dir, &self.home)
                ));
            }
        }
        let entries = &self.import_entries;
        let first = |kind| entries.iter().position(|e| e.kind == kind);
        self.import_selected = entries
            .iter()
            .position(|e| e.kind != PickerKind::Parent && e.name == filter)
            .or_else(|| first(PickerKind::Zip))
            .or_else(|| first(PickerKind::Dir))
            .unwrap_or(0);
        self.import_scroll = 0;
    }

    fn import_navigate(&mut self, dir: &Path) {
        self.import_input.set(picker_dir_input(dir, &self.home));
        self.import_error = None;
        self.refresh_import_entries();
    }

    fn move_import_selection(&mut self, delta: isize) {
        let last = self.import_entries.len().saturating_sub(1);
        self.import_selected = self.import_selected.saturating_add_signed(delta).min(last);
    }

    /// Enter in the import modal: open a folder, or import the selected archive.
    fn activate_import_entry(&mut self) {
        if let Some(entry) = self.import_entries.get(self.import_selected) {
            let (kind, path) = (entry.kind, entry.path.clone());
            match kind {
                PickerKind::Parent | PickerKind::Dir => self.import_navigate(&path),
                PickerKind::Zip => self.execute_import(&path),
            }
            return;
        }
        // Nothing listed matches: fall back to the typed path, e.g. an archive not named .zip.
        let (dir, name) = split_picker_input(self.import_input.as_str(), &self.home);
        if name.is_empty() {
            self.import_error = Some("Pick a .zip archive".to_string());
            return;
        }
        let path = dir.join(name);
        if path.is_dir() {
            self.import_navigate(&path);
        } else {
            self.execute_import(&path);
        }
    }

    fn execute_export(&mut self) {
        let raw = self.export_input.as_str().trim();
        if raw.is_empty() {
            self.export_error = Some("Enter a destination .zip path".to_string());
            return;
        }
        let dest = transfer::expand_tilde_str(raw, &self.home);
        let targets: Vec<&Session> = self
            .export_targets
            .iter()
            .filter_map(|&i| self.sessions.get(i))
            .collect();
        if targets.is_empty() {
            self.export_error = Some("No sessions selected".to_string());
            return;
        }
        match transfer::export_sessions(&targets, &self.meta, &dest) {
            Ok(summary) => {
                let short = shorten_path(&summary.path.to_string_lossy(), Some(&self.home));
                let s = if summary.session_count == 1 { "" } else { "s" };
                self.marked.clear();
                self.export_targets.clear();
                self.export_error = None;
                self.focus = Focus::Sessions;
                self.status_msg = Some((
                    format!(
                        "Exported {} session{s} → {} ({})",
                        summary.session_count,
                        short,
                        transfer::format_bytes(summary.bytes)
                    ),
                    false,
                ));
            }
            Err(err) => {
                self.export_error = Some(err.to_string());
            }
        }
    }

    fn execute_import(&mut self, src: &Path) {
        match transfer::import_archive(
            src,
            &self.home,
            &mut self.meta,
            &self.meta_path,
            self.import_mode,
            None,
        ) {
            Ok(summary) => {
                self.reload_sessions_and_meta();
                self.marked.clear();
                self.import_error = None;
                self.focus = Focus::Sessions;
                let total = summary.total_imported();
                let s = if total == 1 { "" } else { "s" };
                let detail = if summary.skipped_existing > 0 {
                    format!(
                        "{} native, {} handoff, {} skipped",
                        summary.imported_native, summary.imported_handoff, summary.skipped_existing
                    )
                } else {
                    format!(
                        "{} native, {} handoff",
                        summary.imported_native, summary.imported_handoff
                    )
                };
                self.status_msg = Some((format!("Imported {total} session{s} ({detail})"), false));
            }
            Err(err) => {
                self.import_error = Some(err.to_string());
            }
        }
    }

    fn reload_sessions_and_meta(&mut self) {
        self.meta = MetaStore::load(&self.meta_path);
        let include_subagents = self.subagents_loaded || self.filters.include_subagents;
        let imported_dir = transfer::imported_dir_from_meta(&self.meta_path, &self.home);
        let mut sessions = discover::load_all_with_imported_dir(
            &self.home,
            &imported_dir,
            None,
            include_subagents,
        );
        self.meta.apply_to_sessions(&mut sessions);
        self.sessions = sessions;
        self.wrapped_preview = None;
        self.rebuild_folders();
        self.refresh_hits();
    }

    fn tag_modal_items(&self) -> Vec<TagModalItem> {
        let filter = self
            .tag_input
            .as_str()
            .trim()
            .trim_start_matches('#')
            .to_lowercase();
        let mut items = Vec::new();
        if let Some(norm) = normalize_tag(self.tag_input.as_str())
            && !self.meta.tags.contains_key(&norm)
        {
            items.push(TagModalItem::Create(norm));
        }
        for name in self.meta.all_tag_names() {
            if filter.is_empty() || name.contains(&filter) {
                items.push(TagModalItem::Existing(name));
            }
        }
        items
    }

    fn clamp_tag_selection(&mut self) {
        let len = self.tag_modal_items().len();
        if len == 0 {
            self.tag_selected = 0;
            self.tag_scroll = 0;
        } else {
            self.tag_selected = self.tag_selected.min(len - 1);
            self.tag_scroll = self.tag_scroll.min(self.tag_selected);
        }
    }

    fn move_tag_selection(&mut self, delta: isize) {
        let len = self.tag_modal_items().len();
        if len == 0 {
            return;
        }
        let max = (len - 1) as isize;
        self.tag_selected = (self.tag_selected as isize + delta).clamp(0, max) as usize;
    }

    fn group_modal_items(&self) -> Vec<GroupModalItem> {
        let filter = self.group_input.as_str().trim().to_lowercase();
        let all_groups = self.meta.all_group_names();
        let mut items = Vec::new();
        if let Some(norm) = normalize_group(self.group_input.as_str())
            && !all_groups.iter().any(|g| g.eq_ignore_ascii_case(&norm))
        {
            items.push(GroupModalItem::Create(norm));
        }
        for name in all_groups {
            if filter.is_empty() || name.to_lowercase().contains(&filter) {
                items.push(GroupModalItem::Existing(name));
            }
        }
        if filter.is_empty()
            && self
                .selected_session_idx()
                .is_some_and(|idx| self.sessions[idx].group.is_some())
        {
            items.push(GroupModalItem::Ungrouped);
        }
        items
    }

    fn clamp_group_selection(&mut self) {
        let len = self.group_modal_items().len();
        if len == 0 {
            self.group_selected = 0;
            self.group_scroll = 0;
        } else {
            self.group_selected = self.group_selected.min(len - 1);
            self.group_scroll = self.group_scroll.min(self.group_selected);
        }
    }

    fn move_group_selection(&mut self, delta: isize) {
        let len = self.group_modal_items().len();
        if len == 0 {
            return;
        }
        let max = (len - 1) as isize;
        self.group_selected = (self.group_selected as isize + delta).clamp(0, max) as usize;
    }

    fn refresh_preview_matches(&mut self) {
        let query = self.parsed_preview_query();
        self.preview_matches = self
            .wrapped_preview
            .as_ref()
            .map(|w| w.find_all_rows(&query))
            .unwrap_or_default();
        self.preview_match_idx = 0;
        if let Some(&row) = self.preview_matches.first() {
            self.preview_scroll = row.saturating_sub(2);
        }
    }

    fn step_preview_match(&mut self, delta: isize) {
        if self.preview_matches.is_empty() {
            return;
        }
        let len = self.preview_matches.len() as isize;
        self.preview_match_idx = (self.preview_match_idx as isize + delta).rem_euclid(len) as usize;
        let row = self.preview_matches[self.preview_match_idx];
        self.preview_scroll = row.saturating_sub(2);
    }

    fn selected_hit(&self) -> Option<&SearchHit> {
        self.hits.get(self.selected)
    }

    fn selected_session_idx(&self) -> Option<usize> {
        self.selected_hit().map(|h| h.index)
    }

    fn ensure_wrapped(&mut self, width: usize) {
        let Some(session_idx) = self.selected_session_idx() else {
            self.wrapped_preview = None;
            self.preview_matches.clear();
            return;
        };

        let wrap_w = width.max(10);
        let rebuild = self
            .wrapped_preview
            .as_ref()
            .is_none_or(|w| w.session_idx != session_idx || w.width != wrap_w);
        if rebuild {
            let messages = &self.sessions[session_idx].messages;
            self.wrapped_preview = Some(WrappedPreview::build(session_idx, messages, wrap_w));
            if !self.preview_query.is_empty() {
                self.refresh_preview_matches();
            } else {
                self.needs_scroll_to_match = true;
            }
        }

        if self.needs_scroll_to_match && self.preview_query.is_empty() {
            self.needs_scroll_to_match = false;
            let query = self.parsed_query();
            if query.is_empty() {
                self.preview_scroll = 0;
                return;
            }

            let target_loc = self.selected_hit().and_then(|h| h.match_loc).or_else(|| {
                search::find_best_message_line(&self.sessions[session_idx].messages, &query)
                    .map(|(loc, _)| loc)
            });

            let row = target_loc.and_then(|loc| {
                self.wrapped_preview
                    .as_ref()
                    .and_then(|w| w.find_row_for_loc(loc, &query))
            });
            self.preview_scroll = row.map(|r| r.saturating_sub(2)).unwrap_or(0);
        }
    }

    fn move_session(&mut self, delta: isize) {
        if self.hits.is_empty() {
            return;
        }
        let max = (self.hits.len() - 1) as isize;
        let next = (self.selected as isize + delta).clamp(0, max) as usize;
        if next != self.selected {
            self.selected = next;
            self.preview_scroll = 0;
            self.preview_query.clear();
            self.preview_matches.clear();
            self.preview_match_idx = 0;
            self.needs_scroll_to_match = true;
        }
    }

    fn move_folder(&mut self, delta: isize) {
        if self.folders.is_empty() {
            return;
        }
        let cur = self.folder_state.selected().unwrap_or(0) as isize;
        let max = (self.folders.len() - 1) as isize;
        let next = (cur + delta).clamp(0, max) as usize;
        self.folder_state.select(Some(next));
    }

    fn apply_selected_folder(&mut self) {
        if let Some(pos) = self.folder_state.selected()
            && let Some((cwd, _)) = self.folders.get(pos)
        {
            self.filters.cwd = cwd.clone();
            self.refresh_hits();
        }
        self.focus = Focus::Sessions;
    }
}

fn build_folder_list(
    sessions: &[Session],
    include_subagents: bool,
    group: Option<&str>,
) -> Vec<(Option<String>, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut total = 0usize;
    for s in sessions {
        if !include_subagents && s.is_subagent() {
            continue;
        }
        if let Some(target) = group
            && !s
                .group
                .as_deref()
                .is_some_and(|g| g.eq_ignore_ascii_case(target))
        {
            continue;
        }
        total += 1;
        if let Some(cwd) = &s.cwd {
            *counts.entry(cwd.clone()).or_insert(0) += 1;
        }
    }
    let mut items: Vec<(Option<String>, usize)> =
        counts.into_iter().map(|(k, v)| (Some(k), v)).collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    items.insert(0, (None, total));
    items
}

#[derive(Clone, Copy)]
enum KeyboardMode {
    None,
    Kitty,
    ModifyOtherKeys,
}

struct TerminalCleanup {
    alt_screen: bool,
    keyboard_mode: KeyboardMode,
}

impl Drop for TerminalCleanup {
    fn drop(&mut self) {
        let mut out = io::stdout();
        match self.keyboard_mode {
            KeyboardMode::Kitty => {
                let _ = execute!(out, PopKeyboardEnhancementFlags);
            }
            KeyboardMode::ModifyOtherKeys => {
                let _ = out.write_all(b"\x1b[>4;0m");
                let _ = out.flush();
            }
            KeyboardMode::None => {}
        }
        if self.alt_screen {
            let _ = execute!(out, LeaveAlternateScreen);
        }
        let _ = execute!(out, cursor::Show);
        let _ = disable_raw_mode();
    }
}

/// Launch the interactive TUI. Returns `Some(action)` if the user chose to resume or hand off a session.
pub fn run(opts: RunOptions) -> io::Result<Option<LaunchAction>> {
    enable_raw_mode()?;
    let mut cleanup = TerminalCleanup {
        alt_screen: false,
        keyboard_mode: KeyboardMode::None,
    };

    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    cleanup.alt_screen = true;

    // Opt into enhanced key reporting so Shift+Enter is distinguishable from plain Enter.
    // Skip Kitty probing inside tmux to avoid query timeouts, using modifyOtherKeys=1 instead.
    let use_kitty =
        std::env::var_os("TMUX").is_none() && supports_keyboard_enhancement().unwrap_or(false);
    if use_kitty {
        if execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok()
        {
            cleanup.keyboard_mode = KeyboardMode::Kitty;
        }
    } else if stdout.write_all(b"\x1b[>4;1m").is_ok() && stdout.flush().is_ok() {
        cleanup.keyboard_mode = KeyboardMode::ModifyOtherKeys;
    }

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(opts);
    event_loop(&mut terminal, &mut app)
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<Option<LaunchAction>> {
    loop {
        app.poll_background();
        terminal.draw(|frame| render(frame, app))?;

        if app.subagent_rx.is_some() && !event::poll(Duration::from_millis(40))? {
            continue;
        }

        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }

        if let Some(outcome) = handle_key(app, key) {
            return Ok(outcome);
        }
    }
}

/// Returns `Some(None)` to quit, `Some(Some(action))` to launch an agent, or `None` to keep running.
fn handle_key(app: &mut App, key: KeyEvent) -> Option<Option<LaunchAction>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    if ctrl && key.code == KeyCode::Char('c') {
        return Some(None);
    }

    app.status_msg = None;

    // Modals capture all keys so global shortcuts never trigger behind them.
    match app.focus {
        Focus::RenameModal => {
            handle_rename_key(app, key, ctrl, alt);
            return None;
        }
        Focus::TagModal => {
            handle_tag_key(app, key, ctrl, alt);
            return None;
        }
        Focus::GroupModal => {
            handle_group_key(app, key, ctrl, alt);
            return None;
        }
        Focus::SettingsModal => {
            handle_settings_key(app, key, ctrl, alt);
            return None;
        }
        Focus::KeybindsModal => {
            handle_keybinds_key(app, key, ctrl, alt);
            return None;
        }
        Focus::ExportModal => {
            handle_export_key(app, key, ctrl, alt);
            return None;
        }
        Focus::ImportModal => {
            handle_import_key(app, key, ctrl, alt);
            return None;
        }
        Focus::OpenWithModal => return handle_open_with_key(app, key, ctrl, alt),
        Focus::HelpModal => {
            handle_help_key(app, key, ctrl);
            return None;
        }
        _ => {}
    }

    if app.focus != Focus::SelectMode
        && app.settings.keybinds.matches(KeyAction::FindInSession, key)
    {
        if app.focus == Focus::PreviewSearch {
            app.focus = Focus::Sessions;
        } else if app.selected_session_idx().is_some() {
            app.focus = Focus::PreviewSearch;
        }
        return None;
    }

    if app.settings.keybinds.matches(KeyAction::TagFilter, key) {
        app.cycle_tag_filter();
        return None;
    }
    if app.settings.keybinds.matches(KeyAction::ToolFilter, key) {
        app.filters.tool = Tool::next_filter(app.filters.tool);
        app.refresh_hits();
        return None;
    }
    if app.settings.keybinds.matches(KeyAction::TimeFilter, key) {
        app.filters.time_range = app.filters.time_range.next();
        app.refresh_hits();
        return None;
    }
    if app.settings.keybinds.matches(KeyAction::StarFilter, key) {
        app.toggle_starred_filter();
        return None;
    }
    if app.settings.keybinds.matches(KeyAction::Folders, key) {
        if app.show_folders && app.focus == Focus::Folders {
            app.show_folders = false;
            app.focus = Focus::Sessions;
        } else {
            app.show_folders = true;
            app.focus = Focus::Folders;
        }
        return None;
    }
    if app.settings.keybinds.matches(KeyAction::Help, key) {
        app.open_help_modal();
        return None;
    }

    // Sessions-specific remappable actions run before fallback Alt/Ctrl navigation
    // so custom bindings always take precedence.
    if app.focus == Focus::Sessions {
        if app.settings.keybinds.matches(KeyAction::Star, key) {
            app.toggle_star();
            return None;
        }
        if app.settings.keybinds.matches(KeyAction::Tags, key) {
            app.open_tag_modal();
            return None;
        }
        if app.settings.keybinds.matches(KeyAction::Groups, key) {
            app.open_group_modal();
            return None;
        }
        if app.settings.keybinds.matches(KeyAction::Rename, key) {
            app.open_rename_modal();
            return None;
        }
        if app.settings.keybinds.matches(KeyAction::Export, key) {
            app.enter_select_mode();
            return None;
        }
        if app.settings.keybinds.matches(KeyAction::Settings, key) {
            app.open_settings_modal();
            return None;
        }
        if app.settings.keybinds.matches(KeyAction::OpenWith, key) {
            app.open_open_with_modal();
            return None;
        }
        if app.settings.keybinds.matches(KeyAction::ClearQuery, key) {
            app.query.clear();
            app.refresh_hits();
            return None;
        }
    }

    match key.code {
        KeyCode::PageDown => {
            app.preview_scroll = app.preview_scroll.saturating_add(10);
            return None;
        }
        KeyCode::PageUp => {
            app.preview_scroll = app.preview_scroll.saturating_sub(10);
            return None;
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') if alt => {
            app.preview_scroll = app.preview_scroll.saturating_add(10);
            return None;
        }
        KeyCode::Up | KeyCode::Char('k' | 'K') if alt => {
            app.preview_scroll = app.preview_scroll.saturating_sub(10);
            return None;
        }
        KeyCode::Left | KeyCode::Char('h' | 'H') if alt => {
            app.step_group_tab(-1);
            return None;
        }
        KeyCode::Right | KeyCode::Char('l' | 'L') if alt => {
            app.step_group_tab(1);
            return None;
        }
        KeyCode::Char(d @ '1'..='9') if alt => {
            app.jump_group_tab((d as u8 - b'0') as usize);
            return None;
        }
        _ => {}
    }

    match app.focus {
        Focus::RenameModal
        | Focus::TagModal
        | Focus::GroupModal
        | Focus::SettingsModal
        | Focus::KeybindsModal
        | Focus::ExportModal
        | Focus::ImportModal
        | Focus::OpenWithModal
        | Focus::HelpModal => {}
        Focus::SelectMode => {
            if app.settings.keybinds.matches(KeyAction::Export, key) {
                app.exit_select_mode();
                return None;
            }
            match key.code {
                KeyCode::Esc => app.exit_select_mode(),
                KeyCode::Up => app.move_session(-1),
                KeyCode::Down => app.move_session(1),
                KeyCode::Char('k') if !alt => app.move_session(-1),
                KeyCode::Char('j') if !alt => app.move_session(1),
                KeyCode::Char('p') if ctrl => app.move_session(-1),
                KeyCode::Char('n') if ctrl => app.move_session(1),
                KeyCode::Char(' ') if !ctrl && !alt => app.toggle_mark_current(),
                KeyCode::Char('a') if !ctrl && !alt => app.toggle_mark_all_filtered(),
                KeyCode::Enter => app.open_export_modal(),
                KeyCode::Char('i') if !ctrl && !alt => app.open_import_modal(),
                _ => {}
            }
        }
        Focus::PreviewSearch => match key.code {
            KeyCode::Esc => {
                app.preview_query.clear();
                app.preview_matches.clear();
                app.preview_match_idx = 0;
                app.focus = Focus::Sessions;
                app.needs_scroll_to_match = true;
            }
            KeyCode::Enter if shift || alt => app.step_preview_match(-1),
            KeyCode::Enter | KeyCode::Down => app.step_preview_match(1),
            KeyCode::Up => app.step_preview_match(-1),
            KeyCode::Char('n' | 'j') if ctrl => app.step_preview_match(1),
            KeyCode::Char('p' | 'k') if ctrl => app.step_preview_match(-1),
            KeyCode::Char('w') if ctrl => {
                app.preview_query.clear();
                app.refresh_preview_matches();
            }
            _ => {
                if app.preview_query.handle_inline_edit_key(key, ctrl, alt) {
                    app.refresh_preview_matches();
                }
            }
        },
        Focus::Folders => match key.code {
            KeyCode::Up | KeyCode::Char('k') => app.move_folder(-1),
            KeyCode::Down | KeyCode::Char('j') => app.move_folder(1),
            KeyCode::Enter => app.apply_selected_folder(),
            KeyCode::Esc => app.focus = Focus::Sessions,
            _ => {}
        },
        Focus::Sessions => match key.code {
            KeyCode::Up => app.move_session(-1),
            KeyCode::Down => app.move_session(1),
            KeyCode::Char('p' | 'k') if ctrl => app.move_session(-1),
            KeyCode::Char('n' | 'j') if ctrl => app.move_session(1),
            // Match Shift+Enter (Kitty/modifyOtherKeys), Alt+Enter (\x1b\r from terminal Shift+Enter bindings), and Ctrl+Enter.
            KeyCode::Enter if shift || alt || ctrl => app.open_open_with_modal(),
            KeyCode::Enter => {
                if let Some(idx) = app.selected_session_idx() {
                    return Some(Some(LaunchAction::Resume(app.sessions[idx].clone())));
                }
            }
            KeyCode::Esc => {
                if !app.query.is_empty() {
                    app.query.clear();
                    app.refresh_hits();
                } else if app.filters.is_active() {
                    app.filters.clear();
                    app.rebuild_folders();
                    app.refresh_hits();
                } else {
                    return Some(None);
                }
            }
            KeyCode::Char('?') if !ctrl && !alt && app.query.is_empty() => {
                app.open_help_modal();
            }
            _ => {
                if app.query.handle_inline_edit_key(key, ctrl, alt) {
                    app.refresh_hits();
                }
            }
        },
    }

    None
}

fn handle_help_key(app: &mut App, key: KeyEvent, ctrl: bool) {
    if app.settings.keybinds.matches(KeyAction::Help, key) {
        app.focus = Focus::Sessions;
        return;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Enter => app.focus = Focus::Sessions,
        KeyCode::Char('q' | '?') if !ctrl => app.focus = Focus::Sessions,
        KeyCode::Down | KeyCode::Char('j') => {
            app.help_scroll = app.help_scroll.saturating_add(1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.help_scroll = app.help_scroll.saturating_sub(1);
        }
        KeyCode::Char('n') if ctrl => {
            app.help_scroll = app.help_scroll.saturating_add(1);
        }
        KeyCode::Char('p') if ctrl => {
            app.help_scroll = app.help_scroll.saturating_sub(1);
        }
        KeyCode::PageDown => {
            app.help_scroll = app.help_scroll.saturating_add(6);
        }
        KeyCode::PageUp => {
            app.help_scroll = app.help_scroll.saturating_sub(6);
        }
        _ => {}
    }
}

fn handle_settings_key(app: &mut App, key: KeyEvent, ctrl: bool, alt: bool) {
    if app.settings.keybinds.matches(KeyAction::Settings, key) {
        app.focus = Focus::Sessions;
        return;
    }
    match key.code {
        KeyCode::Esc => app.focus = Focus::Sessions,
        KeyCode::Char('q') if !ctrl && !alt => app.focus = Focus::Sessions,
        KeyCode::Up => app.move_settings_selection(-1),
        KeyCode::Down => app.move_settings_selection(1),
        KeyCode::Char('k') if !alt => app.move_settings_selection(-1),
        KeyCode::Char('j') if !alt => app.move_settings_selection(1),
        KeyCode::Char('p') if ctrl => app.move_settings_selection(-1),
        KeyCode::Char('n') if ctrl => app.move_settings_selection(1),
        KeyCode::Left => app.step_selected_setting(-1),
        KeyCode::Char('h') if !alt => app.step_selected_setting(-1),
        KeyCode::Right | KeyCode::Enter => app.step_selected_setting(1),
        KeyCode::Char('l') if !alt => app.step_selected_setting(1),
        KeyCode::Char(' ') if !ctrl && !alt => app.step_selected_setting(1),
        _ => {}
    }
}

fn handle_keybinds_key(app: &mut App, key: KeyEvent, ctrl: bool, alt: bool) {
    if app.keybinds_capturing {
        if key.code == KeyCode::Esc {
            app.keybinds_capturing = false;
            return;
        }
        let action = KeyAction::ALL[app.keybinds_selected];
        let Some(spec) = KeySpec::from_event(key) else {
            app.keybinds_capturing = false;
            app.keybinds_error = Some("Use Ctrl/Alt + key, Tab, or F1-F12".to_string());
            return;
        };
        if let Some(other) = app.settings.keybinds.find_conflict(action, spec) {
            app.keybinds_capturing = false;
            app.keybinds_error = Some(format!("Already bound to {}", other.label()));
            return;
        }
        app.settings.keybinds.set(action, spec);
        app.save_settings();
        app.keybinds_capturing = false;
        app.keybinds_error = None;
        return;
    }

    match key.code {
        KeyCode::Esc => {
            app.keybinds_error = None;
            app.focus = Focus::SettingsModal;
        }
        KeyCode::Char('q') if !ctrl && !alt => {
            app.keybinds_error = None;
            app.focus = Focus::SettingsModal;
        }
        KeyCode::Up => app.move_keybinds_selection(-1),
        KeyCode::Down => app.move_keybinds_selection(1),
        KeyCode::Char('k') if !alt => app.move_keybinds_selection(-1),
        KeyCode::Char('j') if !alt => app.move_keybinds_selection(1),
        KeyCode::Char('p') if ctrl => app.move_keybinds_selection(-1),
        KeyCode::Char('n') if ctrl => app.move_keybinds_selection(1),
        KeyCode::Enter => {
            app.keybinds_error = None;
            app.keybinds_capturing = true;
        }
        KeyCode::Backspace | KeyCode::Delete => {
            let action = KeyAction::ALL[app.keybinds_selected];
            app.settings.keybinds.reset(action);
            app.save_settings();
            app.keybinds_error = None;
        }
        KeyCode::Char('r') if !ctrl && !alt => {
            let action = KeyAction::ALL[app.keybinds_selected];
            app.settings.keybinds.reset(action);
            app.save_settings();
            app.keybinds_error = None;
        }
        KeyCode::Char('w') if ctrl => {
            app.settings.keybinds.reset_all();
            app.save_settings();
            app.keybinds_error = None;
        }
        _ => {}
    }
}

fn handle_open_with_key(
    app: &mut App,
    key: KeyEvent,
    ctrl: bool,
    alt: bool,
) -> Option<Option<LaunchAction>> {
    if app.settings.keybinds.matches(KeyAction::OpenWith, key) {
        app.focus = Focus::Sessions;
        return None;
    }
    match key.code {
        KeyCode::Esc => app.focus = Focus::Sessions,
        KeyCode::Char('q') if !ctrl && !alt => app.focus = Focus::Sessions,
        KeyCode::Up => app.move_open_with_selection(-1),
        KeyCode::Down => app.move_open_with_selection(1),
        KeyCode::Char('k') if !alt => app.move_open_with_selection(-1),
        KeyCode::Char('j') if !alt => app.move_open_with_selection(1),
        KeyCode::Char('p') if ctrl => app.move_open_with_selection(-1),
        KeyCode::Char('n') if ctrl => app.move_open_with_selection(1),
        KeyCode::Enter => {
            if let Some(idx) = app.selected_session_idx()
                && let Some(&target) = app.open_with_tools.get(app.open_with_selected)
            {
                let session = app.sessions[idx].clone();
                if target == session.tool {
                    return Some(Some(LaunchAction::Resume(session)));
                }
                return Some(Some(LaunchAction::Handoff { session, target }));
            }
        }
        _ => {}
    }
    None
}

fn handle_rename_key(app: &mut App, key: KeyEvent, ctrl: bool, alt: bool) {
    match key.code {
        KeyCode::Esc => app.focus = Focus::Sessions,
        KeyCode::Enter => {
            if let Some(idx) = app.selected_session_idx() {
                let input = app.rename_input.as_str().to_string();
                app.meta.set_alias(&mut app.sessions[idx], Some(input));
                app.save_meta();
                app.refresh_hits_keep_selected(idx);
            }
            app.focus = Focus::Sessions;
        }
        _ => {
            app.rename_input.handle_edit_key(key, ctrl, alt);
        }
    }
}

fn handle_export_key(app: &mut App, key: KeyEvent, ctrl: bool, alt: bool) {
    match key.code {
        KeyCode::Esc => {
            app.export_error = None;
            app.focus = Focus::SelectMode;
        }
        KeyCode::Enter => app.execute_export(),
        _ => {
            if app.export_input.handle_edit_key(key, ctrl, alt) {
                app.export_error = None;
            }
        }
    }
}

fn handle_import_key(app: &mut App, key: KeyEvent, ctrl: bool, alt: bool) {
    match key.code {
        KeyCode::Esc => {
            app.import_error = None;
            app.focus = if app.marked.is_empty() {
                Focus::Sessions
            } else {
                Focus::SelectMode
            };
        }
        KeyCode::Tab | KeyCode::BackTab => {
            app.import_mode = match app.import_mode {
                ImportMode::Native => ImportMode::ArchiveOnly,
                ImportMode::ArchiveOnly => ImportMode::Native,
            };
            app.import_error = None;
        }
        KeyCode::Enter => app.activate_import_entry(),
        KeyCode::Up => app.move_import_selection(-1),
        KeyCode::Down => app.move_import_selection(1),
        KeyCode::Char('p') if ctrl => app.move_import_selection(-1),
        KeyCode::Char('n') if ctrl => app.move_import_selection(1),
        // Backspace right after a `/` goes up one folder instead of deleting the slash.
        KeyCode::Backspace
            if !ctrl
                && !alt
                && app.import_input.cursor_at_end()
                && app.import_input.as_str().ends_with('/') =>
        {
            let (dir, _) = split_picker_input(app.import_input.as_str(), &app.home);
            if let Some(parent) = dir.parent() {
                app.import_navigate(parent);
            }
        }
        // As in Emacs: `/` or `~` typed right after a `/` starts a fresh path from root or home.
        KeyCode::Char(c @ ('/' | '~'))
            if !ctrl
                && !alt
                && app.import_input.cursor_at_end()
                && app.import_input.as_str().ends_with('/') =>
        {
            app.import_input.set(c.to_string());
            app.import_error = None;
            app.refresh_import_entries();
        }
        _ => {
            if app.import_input.handle_edit_key(key, ctrl, alt) {
                app.import_error = None;
                app.refresh_import_entries();
            }
        }
    }
}

fn handle_tag_key(app: &mut App, key: KeyEvent, ctrl: bool, alt: bool) {
    match key.code {
        KeyCode::Esc => {
            if !app.tag_input.is_empty() {
                app.tag_input.clear();
                app.tag_selected = 0;
                app.tag_scroll = 0;
            } else {
                app.focus = Focus::Sessions;
            }
        }
        KeyCode::Up => app.move_tag_selection(-1),
        KeyCode::Down => app.move_tag_selection(1),
        KeyCode::Char('k' | 'p') if ctrl => app.move_tag_selection(-1),
        KeyCode::Char('j' | 'n') if ctrl => app.move_tag_selection(1),
        KeyCode::Left if ctrl || alt => app.tag_input.move_word_left(),
        KeyCode::Right if ctrl || alt => app.tag_input.move_word_right(),
        KeyCode::Left => step_selected_tag_color(app, -1),
        KeyCode::Right => step_selected_tag_color(app, 1),
        KeyCode::Char('h') if ctrl => step_selected_tag_color(app, -1),
        KeyCode::Char('l') if ctrl => step_selected_tag_color(app, 1),
        KeyCode::Delete if !ctrl && !alt => delete_selected_tag(app),
        KeyCode::Char('d') if ctrl => delete_selected_tag(app),
        KeyCode::Enter => apply_selected_tag_item(app),
        KeyCode::Char(' ') if !ctrl && !alt && app.tag_input.is_empty() => {
            apply_selected_tag_item(app);
        }
        _ => {
            if app.tag_input.handle_edit_key(key, ctrl, alt) {
                app.tag_selected = 0;
                app.tag_scroll = 0;
            }
        }
    }
}

fn step_selected_tag_color(app: &mut App, delta: isize) {
    let items = app.tag_modal_items();
    let Some(item) = items.get(app.tag_selected) else {
        return;
    };
    match item {
        TagModalItem::Create(_) => {
            app.new_tag_color = app.new_tag_color.step(delta);
        }
        TagModalItem::Existing(name) => {
            app.meta.step_tag_color(name, delta);
            app.save_meta();
        }
    }
}

fn delete_selected_tag(app: &mut App) {
    let items = app.tag_modal_items();
    let Some(TagModalItem::Existing(name)) = items.get(app.tag_selected) else {
        return;
    };
    let name = name.clone();
    let keep_idx = app.selected_session_idx();
    app.meta.delete_tag(&mut app.sessions, &name);
    if app.filters.tag.as_deref() == Some(name.as_str()) {
        app.filters.tag = None;
    }
    app.save_meta();
    app.clamp_tag_selection();
    if let Some(idx) = keep_idx {
        app.refresh_hits_keep_selected(idx);
    }
}

fn apply_selected_tag_item(app: &mut App) {
    let items = app.tag_modal_items();
    let Some(item) = items.get(app.tag_selected).cloned() else {
        return;
    };
    let Some(idx) = app.selected_session_idx() else {
        return;
    };
    match item {
        TagModalItem::Create(name) => {
            let color = app.new_tag_color;
            app.meta
                .create_and_assign_tag(&mut app.sessions[idx], &name, color);
            app.save_meta();
            app.tag_input.clear();
            app.new_tag_color = color.step(1);
            let all = app.meta.all_tag_names();
            app.tag_selected = all.iter().position(|t| t == &name).unwrap_or(0);
            app.refresh_hits_keep_selected(idx);
        }
        TagModalItem::Existing(name) => {
            app.meta.toggle_tag(&mut app.sessions[idx], &name);
            app.save_meta();
            if !app.tag_input.is_empty() {
                app.tag_input.clear();
                let all = app.meta.all_tag_names();
                app.tag_selected = all.iter().position(|t| t == &name).unwrap_or(0);
            }
            app.refresh_hits_keep_selected(idx);
        }
    }
}

fn handle_group_key(app: &mut App, key: KeyEvent, ctrl: bool, alt: bool) {
    match key.code {
        KeyCode::Esc => {
            if !app.group_input.is_empty() {
                app.group_input.clear();
                app.group_selected = 0;
                app.group_scroll = 0;
            } else {
                app.focus = Focus::Sessions;
            }
        }
        KeyCode::Up => app.move_group_selection(-1),
        KeyCode::Down => app.move_group_selection(1),
        KeyCode::Char('k' | 'p') if ctrl => app.move_group_selection(-1),
        KeyCode::Char('j' | 'n') if ctrl => app.move_group_selection(1),
        KeyCode::Delete if !ctrl && !alt => delete_selected_group(app),
        KeyCode::Char('d') if ctrl => delete_selected_group(app),
        KeyCode::Enter => apply_selected_group_item(app),
        _ => {
            if app.group_input.handle_edit_key(key, ctrl, alt) {
                app.group_selected = 0;
                app.group_scroll = 0;
            }
        }
    }
}

fn delete_selected_group(app: &mut App) {
    let items = app.group_modal_items();
    let Some(GroupModalItem::Existing(name)) = items.get(app.group_selected) else {
        return;
    };
    let name = name.clone();
    let keep_idx = app.selected_session_idx();
    app.meta.delete_group(&mut app.sessions, &name);
    if app
        .filters
        .group
        .as_deref()
        .is_some_and(|g| g.eq_ignore_ascii_case(&name))
    {
        app.filters.group = None;
    }
    app.save_meta();
    app.rebuild_folders();
    app.clamp_group_selection();
    if let Some(idx) = keep_idx {
        app.refresh_hits_keep_selected(idx);
    } else {
        app.refresh_hits();
    }
}

fn apply_selected_group_item(app: &mut App) {
    let items = app.group_modal_items();
    let Some(item) = items.get(app.group_selected).cloned() else {
        return;
    };
    let selected_idx = app.selected_session_idx();
    match item {
        GroupModalItem::Create(name) => {
            if let Some(idx) = selected_idx {
                app.meta
                    .create_and_assign_group(&mut app.sessions[idx], &name);
            } else {
                app.meta.ensure_group(&name);
            }
            app.save_meta();
            app.group_input.clear();
            app.rebuild_folders();
            if let Some(idx) = selected_idx {
                app.refresh_hits_keep_selected(idx);
            } else {
                app.refresh_hits();
            }
            app.focus = Focus::Sessions;
        }
        GroupModalItem::Existing(name) => {
            if let Some(idx) = selected_idx {
                let already = app.sessions[idx]
                    .group
                    .as_deref()
                    .is_some_and(|g| g.eq_ignore_ascii_case(&name));
                if already {
                    app.meta.set_group(&mut app.sessions[idx], None);
                } else {
                    app.meta.set_group(&mut app.sessions[idx], Some(&name));
                }
                app.save_meta();
                app.rebuild_folders();
                app.refresh_hits_keep_selected(idx);
            } else {
                app.select_group_tab(Some(name));
            }
            app.group_input.clear();
            app.focus = Focus::Sessions;
        }
        GroupModalItem::Ungrouped => {
            if let Some(idx) = selected_idx {
                app.meta.set_group(&mut app.sessions[idx], None);
                app.save_meta();
                app.rebuild_folders();
                app.refresh_hits_keep_selected(idx);
            }
            app.group_input.clear();
            app.focus = Focus::Sessions;
        }
    }
}

fn render(frame: &mut Frame, app: &mut App) {
    let show_tabs = app.has_group_tabs();
    let (search_area, tabs_area, panes_area, footer_area) = if show_tabs {
        let outer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(1),
                Constraint::Min(5),
                Constraint::Length(1),
            ])
            .split(frame.area());
        (outer[0], Some(outer[1]), outer[2], outer[3])
    } else {
        let outer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(5),
                Constraint::Length(1),
            ])
            .split(frame.area());
        (outer[0], None, outer[1], outer[2])
    };

    render_search_bar(frame, app, search_area);
    if let Some(area) = tabs_area {
        render_group_tabs(frame, app, area);
    }

    if app.show_folders {
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(22),
                Constraint::Percentage(36),
                Constraint::Percentage(42),
            ])
            .split(panes_area);
        render_folders(frame, app, panes[0]);
        render_sessions(frame, app, panes[1]);
        render_preview(frame, app, panes[2]);
    } else {
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
            .split(panes_area);
        render_sessions(frame, app, panes[0]);
        render_preview(frame, app, panes[1]);
    }

    render_footer(frame, app, footer_area);

    match app.focus {
        Focus::RenameModal => render_rename_modal(frame, app),
        Focus::TagModal => render_tag_modal(frame, app),
        Focus::GroupModal => render_group_modal(frame, app),
        Focus::SettingsModal => render_settings_modal(frame, app),
        Focus::KeybindsModal => render_keybinds_modal(frame, app),
        Focus::ExportModal => render_export_modal(frame, app),
        Focus::ImportModal => render_import_modal(frame, app),
        Focus::OpenWithModal => render_open_with_modal(frame, app),
        Focus::HelpModal => render_help_modal(frame, app),
        _ => {}
    }
}

fn render_group_tabs(frame: &mut Frame, app: &App, area: Rect) {
    let tabs = app.group_tabs();
    if tabs.len() <= 1 || area.width == 0 {
        return;
    }
    let active_idx = match &app.filters.group {
        None => 0,
        Some(active) => tabs
            .iter()
            .position(|t| t.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(active)))
            .unwrap_or(0),
    };

    struct TabEntry {
        label: String,
        count: usize,
        active: bool,
        width: usize,
    }

    let entries: Vec<TabEntry> = tabs
        .iter()
        .enumerate()
        .map(|(i, group)| {
            let label = group.as_deref().unwrap_or("All").to_string();
            let count = app.count_sessions_in_group(group.as_deref());
            let count_str = count.to_string();
            // Active pill: " <label> <count> ", inactive: " <label> <count> "
            let width = 1 + display_width(&label) + 1 + display_width(&count_str) + 1;
            TabEntry {
                label,
                count,
                active: i == active_idx,
                width,
            }
        })
        .collect();

    let max_w = area.width as usize;
    let total_w: usize =
        1 + entries.iter().map(|e| e.width).sum::<usize>() + entries.len().saturating_sub(1);

    let (start_idx, end_idx) = if total_w <= max_w {
        (0, entries.len())
    } else {
        // Keep the active tab in view, expanding symmetrically within available width.
        let avail = max_w.saturating_sub(4);
        let mut s = active_idx;
        let mut e = active_idx + 1;
        let mut used = entries[active_idx].width;
        loop {
            let mut grew = false;
            if e < entries.len() && used + 1 + entries[e].width <= avail {
                used += 1 + entries[e].width;
                e += 1;
                grew = true;
            }
            if s > 0 && used + 1 + entries[s - 1].width <= avail {
                used += 1 + entries[s - 1].width;
                s -= 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        (s, e)
    };

    let mut spans = vec![Span::raw(" ")];
    if start_idx > 0 {
        spans.push(Span::styled("‹ ", Style::default().fg(COL_DIM)));
    }
    for (offset, entry) in entries[start_idx..end_idx].iter().enumerate() {
        if offset > 0 {
            spans.push(Span::raw(" "));
        }
        if entry.active {
            spans.push(Span::styled(
                format!(" {} {} ", entry.label, entry.count),
                Style::default()
                    .fg(Color::Black)
                    .bg(COL_ACCENT)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                format!(" {} ", entry.label),
                Style::default().fg(COL_MUTED).bg(COL_BAR_BG),
            ));
            spans.push(Span::styled(
                format!("{} ", entry.count),
                Style::default().fg(COL_DIM).bg(COL_BAR_BG),
            ));
        }
    }
    if end_idx < entries.len() {
        spans.push(Span::styled(" ›", Style::default().fg(COL_DIM)));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn pane_block<'a>(title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style(focused))
        .padding(Padding::horizontal(1))
        .title(title)
}

fn render_search_bar(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::Sessions;
    let title = Line::from(vec![
        Span::styled(
            " thrdr ",
            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{}/{} ", app.hits.len(), app.visible_total_sessions()),
            Style::default().fg(COL_DIM),
        ),
    ]);

    let block = pane_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Only show active filter chips on the right side of the search bar.
    let mut chips: Vec<Span> = Vec::new();
    if let Some(t) = app.filters.tool {
        chips.push(Span::styled(
            format!(" {t} "),
            Style::default()
                .fg(Color::Black)
                .bg(tool_color(t))
                .add_modifier(Modifier::BOLD),
        ));
    }
    if app.filters.time_range != search::TimeRange::All {
        chips.push(Span::styled(
            format!(" {} ", app.filters.time_range.label()),
            Style::default()
                .fg(Color::Black)
                .bg(COL_ACCENT)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(c) = &app.filters.cwd {
        let short = shorten_path(c, Some(&app.home));
        let compact = truncate_chars(&short, 20);
        chips.push(Span::styled(
            format!(" {compact} "),
            Style::default()
                .fg(Color::Black)
                .bg(COL_ACCENT)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(t) = &app.filters.tag {
        chips.push(Span::styled(
            format!(" #{t} "),
            Style::default()
                .fg(Color::Black)
                .bg(app.meta.tag_color(t).to_ratatui())
                .add_modifier(Modifier::BOLD),
        ));
    }
    if app.filters.starred_only {
        chips.push(Span::styled(
            " ★ starred ",
            Style::default()
                .fg(Color::Black)
                .bg(COL_STAR)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let inner_w = inner.width as usize;
    let chips_len: usize = chips
        .iter()
        .map(|c| display_width(&c.content))
        .sum::<usize>()
        + chips.len().saturating_sub(1);

    let full_budget = inner_w.saturating_sub(2);
    let chips_budget = inner_w.saturating_sub(2 + chips_len + 2);
    let show_chips = !chips.is_empty() && inner_w >= 2 + chips_len + 6;
    let query_cols =
        display_width(app.query.as_str()) + usize::from(focused && app.query.cursor_at_end());
    let query_budget = if show_chips && query_cols <= chips_budget {
        chips_budget
    } else {
        full_budget
    };

    let mut left_spans = vec![Span::styled(
        "❯ ",
        Style::default()
            .fg(if focused { COL_ACCENT } else { COL_DIM })
            .add_modifier(Modifier::BOLD),
    )];

    let query_spans = if focused {
        app.query.render_spans_with(
            query_budget,
            "search titles, tags, chats…",
            Style::default(),
        )
    } else {
        vec![Span::raw(truncate_width(app.query.as_str(), query_budget))]
    };
    let query_w: usize = query_spans.iter().map(|s| display_width(&s.content)).sum();
    let left_len = 2 + query_w;
    left_spans.extend(query_spans);

    let gap = inner_w.saturating_sub(left_len + chips_len);
    if !chips.is_empty() && gap >= 2 {
        left_spans.push(Span::raw(" ".repeat(gap)));
        for (i, chip) in chips.into_iter().enumerate() {
            if i > 0 {
                left_spans.push(Span::raw(" "));
            }
            left_spans.push(chip);
        }
    }

    frame.render_widget(Paragraph::new(Line::from(left_spans)), inner);
}

fn render_folders(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Folders;
    let items: Vec<ListItem> = app
        .folders
        .iter()
        .map(|(cwd, count)| {
            let label = match cwd {
                Some(p) => shorten_path(p, Some(&app.home)),
                None => "All folders".to_string(),
            };
            ListItem::new(Line::from(vec![
                Span::raw(label),
                Span::styled(format!(" {count}"), Style::default().fg(COL_DIM)),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(pane_block(" Folders ", focused))
        .highlight_style(
            Style::default()
                .bg(COL_SEL_BG)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▎ ");

    frame.render_stateful_widget(list, area, &mut app.folder_state);
}

fn render_sessions(frame: &mut Frame, app: &mut App, area: Rect) {
    let select_mode = matches!(app.focus, Focus::SelectMode | Focus::ExportModal);
    let title: Line = if select_mode {
        Line::from(vec![
            Span::raw(" Sessions "),
            Span::styled(
                format!("· {} selected ", app.marked.len()),
                Style::default()
                    .fg(COL_ASSISTANT)
                    .add_modifier(Modifier::BOLD),
            ),
        ])
    } else {
        Line::from(" Sessions ")
    };
    let block = pane_block(
        title,
        matches!(app.focus, Focus::Sessions | Focus::SelectMode),
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.hits.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No matching sessions.",
                Style::default().fg(COL_DIM),
            ))),
            inner,
        );
        return;
    }

    // Virtualize list: only build & highlight the rows actually visible on screen.
    let visible_items = (inner.height as usize / 2).max(1);
    if app.selected < app.list_scroll {
        app.list_scroll = app.selected;
    } else if app.selected >= app.list_scroll + visible_items {
        app.list_scroll = app.selected + 1 - visible_items;
    }

    let start = app.list_scroll;
    let end = (start + visible_items).min(app.hits.len());
    let inner_w = inner.width as usize;

    let parsed_query = app.parsed_query();
    let mut lines = Vec::with_capacity((end - start) * 2);

    for (offset, hit) in app.hits[start..end].iter().enumerate() {
        let row_idx = start + offset;
        let is_sel = row_idx == app.selected;
        let s = &app.sessions[hit.index];
        let t_col = tool_color(s.tool);

        let bg = if is_sel { Some(COL_SEL_BG) } else { None };
        let base = apply_bg(
            if is_sel {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            },
            bg,
        );
        let dim = apply_bg(
            Style::default().fg(if is_sel { COL_MUTED } else { COL_DIM }),
            bg,
        );
        let dot = apply_bg(Style::default().fg(t_col), bg);
        let marker = if is_sel {
            Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
        } else {
            Span::raw(" ")
        };

        // Line 1: marker + optional checkmark + optional tree branch + tool dot + truncated title + relative date
        let rel_date = s.relative_date();
        let date_w = display_width(&rel_date);
        let branch_style = apply_bg(Style::default().fg(COL_BORDER), bg);

        let mut line1 = vec![marker.clone()];
        let mut prefix_w = 1usize;

        if select_mode {
            let is_marked = app.marked.contains(&s.storage_key());
            if is_marked {
                line1.push(Span::styled(
                    " ✓",
                    apply_bg(
                        Style::default()
                            .fg(COL_ASSISTANT)
                            .add_modifier(Modifier::BOLD),
                        bg,
                    ),
                ));
            } else {
                line1.push(Span::styled(" ·", dim));
            }
            prefix_w += 2;
        }

        if let Some(branch) = hit.tree_branch {
            line1.push(Span::styled(format!("  {branch} "), branch_style));
            line1.push(Span::styled("● ", dot));
            prefix_w += 6;
        } else {
            line1.push(Span::styled(" ● ", dot));
            prefix_w += 3;
        }
        if s.starred {
            line1.push(Span::styled(
                "★ ",
                apply_bg(Style::default().fg(COL_STAR), bg),
            ));
            prefix_w += display_width("★ ");
        }
        let title_budget = inner_w.saturating_sub(prefix_w + date_w + 2);
        let title_text = truncate_width(&s.title, title_budget);
        let title_w = display_width(&title_text);
        let right_pad = inner_w.saturating_sub(prefix_w + title_w + date_w);

        line1.extend(highlight_spans(&title_text, &parsed_query, base, true));
        if right_pad > 0 {
            line1.push(Span::styled(" ".repeat(right_pad), dim));
        }
        line1.push(Span::styled(rel_date, dim));

        // Line 2: marker + indent + optional sub/imported badge + tool name + separator + snippet or folder/tags
        let tool_name = s.tool.to_string();
        let tool_w = display_width(&tool_name);
        let mut line2 = vec![marker];
        let mut sub_prefix_w = 1;

        if select_mode {
            line2.push(Span::styled("  ", dim));
            sub_prefix_w += 2;
        }

        if let Some(branch) = hit.tree_branch {
            let cont = if branch == '├' { '│' } else { ' ' };
            line2.push(Span::styled(format!("  {cont}   "), branch_style));
            sub_prefix_w += 6;
        } else {
            line2.push(Span::styled("   ", dim));
            sub_prefix_w += 3;
        }

        if s.is_subagent() {
            line2.push(Span::styled("sub · ", dim));
            sub_prefix_w += 6;
        }

        if s.is_imported() {
            line2.push(Span::styled("imported · ", dim));
            sub_prefix_w += 11;
        }

        line2.push(Span::styled(tool_name, dot));
        line2.push(Span::styled(" · ", dim));
        sub_prefix_w += tool_w + 3;

        if app.filters.group.is_none()
            && let Some(grp) = &s.group
        {
            let grp_disp = truncate_width(grp, 14);
            let grp_w = display_width(&grp_disp);
            line2.push(Span::styled(
                grp_disp,
                apply_bg(Style::default().fg(COL_ACCENT), bg),
            ));
            line2.push(Span::styled(" · ", dim));
            sub_prefix_w += grp_w + 3;
        }
        let sub_budget = inner_w.saturating_sub(sub_prefix_w);

        let used_sub_w = if let Some(snippet) = &hit.snippet {
            let trimmed_snip = truncate_width(snippet, sub_budget.saturating_sub(2));
            let w = display_width(&trimmed_snip) + 2;
            line2.push(Span::styled("↳ ", dim));
            line2.extend(highlight_spans(&trimmed_snip, &parsed_query, dim, false));
            w
        } else {
            let cwd_raw = s.compact_cwd(Some(&app.home));
            if s.tags.is_empty() || sub_budget < 14 {
                let compact = truncate_width(&cwd_raw, sub_budget);
                let w = display_width(&compact);
                line2.extend(highlight_spans(&compact, &parsed_query, dim, true));
                w
            } else {
                let desired_tags_w: usize = s
                    .tags
                    .iter()
                    .enumerate()
                    .map(|(i, t)| usize::from(i > 0) + 1 + display_width(t))
                    .sum();
                let cwd_raw_w = display_width(&cwd_raw);
                let cwd_cap = if cwd_raw_w + 2 + desired_tags_w <= sub_budget {
                    cwd_raw_w
                } else {
                    sub_budget
                        .saturating_sub(desired_tags_w + 2)
                        .max(10.min(cwd_raw_w))
                };
                let compact = truncate_width(&cwd_raw, cwd_cap);
                let mut used = display_width(&compact);
                line2.extend(highlight_spans(&compact, &parsed_query, dim, true));

                let mut rem = sub_budget.saturating_sub(used);
                if rem >= 4 {
                    line2.push(Span::styled("  ", dim));
                    used += 2;
                    rem -= 2;
                    let mut shown = 0usize;
                    for (i, tag) in s.tags.iter().enumerate() {
                        let label = format!("#{tag}");
                        let sep_w = usize::from(shown > 0);
                        let label_w = display_width(&label);
                        let left_after = s.tags.len() - i - 1;
                        let reserve = if left_after > 0 { 4 } else { 0 };
                        if sep_w + label_w + reserve <= rem {
                            if shown > 0 {
                                line2.push(Span::styled(" ", dim));
                                used += 1;
                                rem -= 1;
                            }
                            let tag_style = apply_bg(
                                Style::default().fg(app.meta.tag_color(tag).to_ratatui()),
                                bg,
                            );
                            line2.extend(highlight_spans(&label, &parsed_query, tag_style, false));
                            used += label_w;
                            rem -= label_w;
                            shown += 1;
                        } else {
                            let hidden = s.tags.len() - i;
                            let more = format!("+{hidden}");
                            let more_w = display_width(&more);
                            let more_sep = usize::from(shown > 0);
                            if more_sep + more_w <= rem {
                                if shown > 0 {
                                    line2.push(Span::styled(" ", dim));
                                    used += 1;
                                }
                                line2.push(Span::styled(more, dim));
                                used += more_w;
                            }
                            break;
                        }
                    }
                }
                used
            }
        };

        if is_sel {
            let tail = inner_w.saturating_sub(sub_prefix_w + used_sub_w);
            if tail > 0 {
                line2.push(Span::styled(" ".repeat(tail), dim));
            }
        }

        lines.push(Line::from(line1));
        lines.push(Line::from(line2));
    }

    frame.render_widget(Paragraph::new(lines), inner);

    if app.hits.len() > visible_items {
        let mut sb_state = ScrollbarState::new(app.hits.len()).position(app.selected);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(Style::default().fg(Color::Indexed(237)))
            .thumb_style(Style::default().fg(COL_DIM));
        let sb_area = Rect {
            x: area.x + area.width.saturating_sub(1),
            y: area.y + 1,
            width: 1,
            height: area.height.saturating_sub(2),
        };
        frame.render_stateful_widget(scrollbar, sb_area, &mut sb_state);
    }
}

fn render_preview(frame: &mut Frame, app: &mut App, area: Rect) {
    let block = pane_block(" Preview ", app.focus == Focus::PreviewSearch);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(idx) = app.selected_session_idx() else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No matching sessions.",
                Style::default().fg(COL_DIM),
            ))),
            inner,
        );
        return;
    };

    let show_in_session_bar = app.focus == Focus::PreviewSearch || !app.preview_query.is_empty();
    let use_preview_query = !app.preview_query.is_empty();
    let parsed_query = if use_preview_query {
        app.parsed_preview_query()
    } else {
        app.parsed_query()
    };
    let dim = Style::default().fg(COL_DIM);
    let bold = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);

    let has_tags = !app.sessions[idx].tags.is_empty();
    let show_cmd = app.settings.show_resume_cmd;
    let header_height = 3 + u16::from(show_cmd) + u16::from(has_tags);

    let (header_area, search_bar_area, body_area) = if show_in_session_bar {
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(header_height),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        (sections[0], Some(sections[1]), sections[2])
    } else {
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(header_height), Constraint::Min(1)])
            .split(inner);
        (sections[0], None, sections[1])
    };

    let s = &app.sessions[idx];
    let inner_w = inner.width as usize;

    // Header Line 1: optional star + bold title + right-aligned colored tool pill
    let tool_pill_text = format!(" {} ", s.tool);
    let pill_w = display_width(&tool_pill_text);
    let star_w = if s.starred { display_width("★ ") } else { 0 };
    let title_budget = inner_w.saturating_sub(pill_w + star_w + 2);
    let title_disp = truncate_width(&s.title, title_budget);
    let title_gap = inner_w.saturating_sub(star_w + display_width(&title_disp) + pill_w);
    let mut header_line1 = Vec::new();
    if s.starred {
        header_line1.push(Span::styled("★ ", Style::default().fg(COL_STAR)));
    }
    header_line1.extend(highlight_spans(
        &title_disp,
        &parsed_query,
        bold,
        !use_preview_query,
    ));
    if title_gap > 0 {
        header_line1.push(Span::raw(" ".repeat(title_gap)));
    }
    header_line1.push(Span::styled(
        tool_pill_text,
        Style::default()
            .fg(Color::Black)
            .bg(tool_color(s.tool))
            .add_modifier(Modifier::BOLD),
    ));

    // Header Line 2: Dir + date + optional group
    let date_str = s.display_date();
    let grp_suffix_w = s
        .group
        .as_deref()
        .map(|g| 5 + display_width(g).min(18))
        .unwrap_or(0);
    let cwd_budget = inner_w.saturating_sub(date_str.chars().count() + grp_suffix_w + 8);
    let cwd_display = truncate_chars(&s.short_cwd(Some(&app.home)), cwd_budget);
    let mut header_line2 = vec![Span::styled("dir ", dim)];
    header_line2.extend(highlight_spans(
        &cwd_display,
        &parsed_query,
        Style::default().fg(COL_MUTED),
        !use_preview_query,
    ));
    header_line2.push(Span::styled("  ·  ", dim));
    header_line2.push(Span::styled(date_str, dim));
    if let Some(grp) = &s.group {
        header_line2.push(Span::styled("  ·  ", dim));
        header_line2.push(Span::styled(
            truncate_width(grp, 18),
            Style::default().fg(COL_ACCENT),
        ));
    }

    let mut header_lines = vec![Line::from(header_line1), Line::from(header_line2)];

    if show_cmd {
        let cmd_preview = truncate_chars(&resume::command_preview(s), inner_w.saturating_sub(4));
        header_lines.push(Line::from(vec![
            Span::styled("cmd ", dim),
            Span::styled(cmd_preview, Style::default().fg(tool_color(s.tool))),
        ]));
    }

    if has_tags {
        let mut tag_line = vec![Span::styled("tag ", dim)];
        let mut used = 4usize;
        for (i, tag) in s.tags.iter().enumerate() {
            let pill = format!(" {tag} ");
            let pill_w = display_width(&pill);
            let sep_w = usize::from(i > 0);
            let remaining = s.tags.len() - i - 1;
            let reserve = if remaining > 0 { 4 } else { 0 };
            if used + sep_w + pill_w + reserve <= inner_w {
                if i > 0 {
                    tag_line.push(Span::raw(" "));
                    used += 1;
                }
                tag_line.push(Span::styled(
                    pill,
                    Style::default()
                        .fg(Color::Black)
                        .bg(app.meta.tag_color(tag).to_ratatui())
                        .add_modifier(Modifier::BOLD),
                ));
                used += pill_w;
            } else {
                let more = format!(" +{}", s.tags.len() - i);
                if used + display_width(&more) <= inner_w {
                    tag_line.push(Span::styled(more, dim));
                }
                break;
            }
        }
        header_lines.push(Line::from(tag_line));
    }

    header_lines.push(Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    )));
    let header = Paragraph::new(header_lines);
    frame.render_widget(header, header_area);

    let wrap_width = if use_preview_query {
        (body_area.width as usize).saturating_sub(1)
    } else {
        body_area.width as usize
    };
    app.ensure_wrapped(wrap_width);

    if let Some(bar_area) = search_bar_area {
        let count_text = if app.preview_query.is_empty() {
            String::new()
        } else if app.preview_matches.is_empty() {
            " 0/0 ".to_string()
        } else {
            format!(
                " {}/{} ",
                app.preview_match_idx + 1,
                app.preview_matches.len()
            )
        };
        let count_w = count_text.chars().count();
        let query_budget = (bar_area.width as usize).saturating_sub(3 + count_w);
        let mut bar_spans = vec![Span::styled(
            " / ",
            Style::default()
                .fg(COL_ACCENT)
                .bg(COL_BAR_BG)
                .add_modifier(Modifier::BOLD),
        )];
        let query_spans = if app.focus == Focus::PreviewSearch {
            app.preview_query
                .render_spans_with(query_budget, "", Style::default().bg(COL_BAR_BG))
        } else {
            vec![Span::styled(
                truncate_width(app.preview_query.as_str(), query_budget),
                Style::default().bg(COL_BAR_BG),
            )]
        };
        let query_w: usize = query_spans.iter().map(|s| display_width(&s.content)).sum();
        bar_spans.extend(query_spans);
        let used = 3 + query_w;
        let pad = (bar_area.width as usize).saturating_sub(used + count_w);
        if pad > 0 {
            bar_spans.push(Span::styled(
                " ".repeat(pad),
                Style::default().bg(COL_BAR_BG),
            ));
        }
        if !count_text.is_empty() {
            bar_spans.push(Span::styled(
                count_text,
                Style::default()
                    .fg(Color::Yellow)
                    .bg(COL_BAR_BG)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(bar_spans)), bar_area);
    }

    let Some(wrapped) = &app.wrapped_preview else {
        return;
    };
    if wrapped.rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("(no text messages found)", dim))),
            body_area,
        );
        return;
    }

    let viewport = body_area.height as usize;
    let max_scroll = wrapped.rows.len().saturating_sub(viewport);
    if app.preview_scroll > max_scroll {
        app.preview_scroll = max_scroll;
    }

    let start = app.preview_scroll;
    let end = (start + viewport).min(wrapped.rows.len());
    let active_match_row = app.preview_matches.get(app.preview_match_idx).copied();
    let content_w = body_area.width as usize;

    // Style & highlight ONLY the visible viewport rows (~30 lines).
    let visible_lines: Vec<Line> = wrapped.rows[start..end]
        .iter()
        .enumerate()
        .map(|(offset, row)| {
            let row_idx = start + offset;
            let mut spans = Vec::new();
            let avail_w = if use_preview_query {
                if active_match_row == Some(row_idx) {
                    spans.push(Span::styled("▎", Style::default().fg(Color::LightRed)));
                } else {
                    spans.push(Span::raw(" "));
                }
                content_w.saturating_sub(1)
            } else {
                content_w
            };

            match row.kind {
                RowKind::RoleUser => {
                    let label = " you ";
                    let rule_len = avail_w.saturating_sub(label.len() + 2);
                    spans.push(Span::styled("──", Style::default().fg(COL_BORDER)));
                    spans.push(Span::styled(
                        label,
                        Style::default().fg(COL_USER).add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::styled(
                        "─".repeat(rule_len),
                        Style::default().fg(COL_BORDER),
                    ));
                }
                RowKind::RoleAssistant => {
                    let label = " assistant ";
                    let rule_len = avail_w.saturating_sub(label.len() + 2);
                    spans.push(Span::styled("──", Style::default().fg(COL_BORDER)));
                    spans.push(Span::styled(
                        label,
                        Style::default()
                            .fg(COL_ASSISTANT)
                            .add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::styled(
                        "─".repeat(rule_len),
                        Style::default().fg(COL_BORDER),
                    ));
                }
                RowKind::Heading => {
                    let style = Style::default()
                        .fg(COL_HEADING)
                        .add_modifier(Modifier::BOLD);
                    spans.extend(render_markdown_spans(&row.text, &parsed_query, style));
                }
                RowKind::CodeFence => {
                    let label_w = row.text.chars().count();
                    let rule_len = avail_w.saturating_sub(label_w + 2);
                    spans.push(Span::styled("──", Style::default().fg(COL_BORDER)));
                    if !row.text.is_empty() {
                        spans.push(Span::styled(row.text.clone(), dim));
                    }
                    spans.push(Span::styled(
                        "─".repeat(rule_len),
                        Style::default().fg(COL_BORDER),
                    ));
                }
                RowKind::Code => {
                    let code_style = Style::default().fg(COL_CODE_FG).bg(COL_CODE_BG);
                    spans.push(Span::styled(" ", code_style));
                    spans.extend(highlight_spans(&row.text, &parsed_query, code_style, false));
                    let pad = avail_w.saturating_sub(row.text.chars().count() + 1);
                    if pad > 0 {
                        spans.push(Span::styled(" ".repeat(pad), code_style));
                    }
                }
                RowKind::Quote => {
                    let quote_style = Style::default()
                        .fg(COL_QUOTE)
                        .add_modifier(Modifier::ITALIC);
                    spans.push(Span::styled("│ ", Style::default().fg(COL_BORDER)));
                    spans.extend(render_markdown_spans(&row.text, &parsed_query, quote_style));
                }
                RowKind::Blank => {}
                RowKind::Text => {
                    spans.extend(render_markdown_spans(
                        &row.text,
                        &parsed_query,
                        Style::default(),
                    ));
                }
            }
            Line::from(spans)
        })
        .collect();

    frame.render_widget(Paragraph::new(visible_lines), body_area);

    if wrapped.rows.len() > viewport {
        let mut sb_state = ScrollbarState::new(wrapped.rows.len()).position(app.preview_scroll);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(Style::default().fg(Color::Indexed(237)))
            .thumb_style(Style::default().fg(COL_DIM));
        let sb_area = Rect {
            x: area.x + area.width.saturating_sub(1),
            y: body_area.y,
            width: 1,
            height: body_area.height,
        };
        frame.render_stateful_widget(scrollbar, sb_area, &mut sb_state);
    }
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    if app.focus == Focus::Sessions
        && let Some((msg, is_err)) = &app.status_msg
    {
        let (icon, icon_color, msg_color) = if *is_err {
            ("✗ ", Color::Red, Color::Red)
        } else {
            ("✓ ", COL_ASSISTANT, COL_MUTED)
        };
        let budget = (area.width as usize).saturating_sub(3);
        let text = truncate_width(msg, budget);
        let line = Line::from(vec![
            Span::raw(" "),
            Span::styled(
                icon,
                Style::default().fg(icon_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(text, Style::default().fg(msg_color)),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }

    let kb = &app.settings.keybinds;
    let pairs: Vec<(String, &'static str)> = match app.focus {
        Focus::Sessions => vec![
            ("⏎".to_string(), "resume"),
            ("⇧⏎".to_string(), "open"),
            (kb.label(KeyAction::Star), "star"),
            (kb.label(KeyAction::Tags), "tags"),
            (kb.label(KeyAction::Settings), "settings"),
            ("?".to_string(), "keys"),
        ],
        Focus::SelectMode => vec![
            ("↑↓/jk".to_string(), "move"),
            ("Space".to_string(), "toggle"),
            ("a".to_string(), "all"),
            ("⏎".to_string(), "export"),
            ("i".to_string(), "import"),
            ("Esc".to_string(), "cancel"),
        ],
        Focus::Folders => vec![
            ("↑↓/jk".to_string(), "move"),
            ("⏎".to_string(), "filter"),
            ("Esc".to_string(), "back"),
            (kb.label(KeyAction::Folders), "close"),
        ],
        Focus::PreviewSearch => vec![
            ("⏎/↓/^n".to_string(), "next"),
            ("↑/^p".to_string(), "prev"),
            ("Alt+jk".to_string(), "scroll"),
            ("Esc".to_string(), "back"),
        ],
        Focus::RenameModal => vec![
            ("⏎".to_string(), "save"),
            ("^W".to_string(), "reset"),
            ("Esc".to_string(), "cancel"),
        ],
        Focus::TagModal => vec![
            ("↑↓".to_string(), "select"),
            ("⏎/Space".to_string(), "toggle"),
            ("←→".to_string(), "color"),
            ("^D".to_string(), "delete"),
            ("Esc".to_string(), "done"),
        ],
        Focus::GroupModal => vec![
            ("↑↓".to_string(), "select"),
            ("⏎".to_string(), "assign"),
            ("^D".to_string(), "delete"),
            ("Esc".to_string(), "done"),
        ],
        Focus::SettingsModal => vec![
            ("↑↓".to_string(), "select"),
            ("⏎/←→".to_string(), "toggle"),
            ("Esc".to_string(), "done"),
        ],
        Focus::KeybindsModal if app.keybinds_capturing => vec![("Esc".to_string(), "cancel")],
        Focus::KeybindsModal => vec![
            ("↑↓".to_string(), "select"),
            ("⏎".to_string(), "rebind"),
            ("r".to_string(), "reset"),
            ("^W".to_string(), "reset all"),
            ("Esc".to_string(), "back"),
        ],
        Focus::ExportModal => vec![
            ("⏎".to_string(), "export"),
            ("^W".to_string(), "clear"),
            ("Esc".to_string(), "back"),
        ],
        Focus::ImportModal => vec![
            ("⏎".to_string(), "open/import"),
            ("↑↓".to_string(), "pick"),
            ("⌫".to_string(), "up"),
            ("Tab".to_string(), "mode"),
            ("^W".to_string(), "clear"),
            ("Esc".to_string(), "cancel"),
        ],
        Focus::OpenWithModal => vec![
            ("↑↓".to_string(), "select"),
            ("⏎".to_string(), "open"),
            ("Esc".to_string(), "cancel"),
        ],
        Focus::HelpModal => vec![("↑↓".to_string(), "scroll"), ("Esc".to_string(), "close")],
    };

    let max_w = area.width as usize;
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1usize;
    for (i, (key, desc)) in pairs.into_iter().enumerate() {
        let sep_w = if i > 0 { 2 } else { 0 };
        let item_w = display_width(&key) + 1 + display_width(desc);
        if used + sep_w + item_w > max_w {
            break;
        }
        if i > 0 {
            spans.push(Span::raw("  "));
            used += 2;
        }
        spans.push(Span::styled(
            key,
            Style::default().fg(COL_MUTED).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {desc}"),
            Style::default().fg(COL_DIM),
        ));
        used += item_w;
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_settings_modal(frame: &mut Frame, app: &App) {
    let width = frame.area().width.saturating_sub(4).clamp(36, 54);
    let height = (SETTINGS_COUNT + 4) as u16;
    let popup = centered_rect(width, height, frame.area());

    let title = Line::from(vec![Span::styled(
        " Settings ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let tool_val = app
        .settings
        .default_tool
        .map(|t| t.to_string())
        .unwrap_or_else(|| "all".to_string());
    let tool_active = app.settings.default_tool.is_some();

    let time_val = app.settings.default_time_range.label().to_string();
    let time_active = app.settings.default_time_range != search::TimeRange::All;

    let (sub_val, sub_style) = if app.subagent_rx.is_some() && app.settings.show_subagents {
        (
            "loading…".to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if app.settings.show_subagents {
        (
            "on".to_string(),
            Style::default()
                .fg(COL_ASSISTANT)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        ("off".to_string(), Style::default().fg(COL_DIM))
    };

    let rows: [(&str, String, Style); SETTINGS_COUNT] = [
        ("Show subagents", sub_val, sub_style),
        (
            "Default tool",
            tool_val,
            if tool_active {
                Style::default()
                    .fg(app
                        .settings
                        .default_tool
                        .map(tool_color)
                        .unwrap_or(COL_ACCENT))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_DIM)
            },
        ),
        (
            "Default time range",
            time_val,
            if time_active {
                Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_DIM)
            },
        ),
        (
            "Show resume command",
            if app.settings.show_resume_cmd {
                "on".to_string()
            } else {
                "off".to_string()
            },
            if app.settings.show_resume_cmd {
                Style::default()
                    .fg(COL_ASSISTANT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_DIM)
            },
        ),
        (
            "Pin starred sessions",
            if app.settings.pin_starred {
                "on".to_string()
            } else {
                "off".to_string()
            },
            if app.settings.pin_starred {
                Style::default()
                    .fg(COL_ASSISTANT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_DIM)
            },
        ),
        {
            let custom = app.settings.keybinds.custom_count();
            if custom > 0 {
                (
                    "Keybindings",
                    format!("{custom} custom →"),
                    Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
                )
            } else {
                (
                    "Keybindings",
                    "edit →".to_string(),
                    Style::default().fg(COL_MUTED),
                )
            }
        },
    ];

    let mut lines = Vec::with_capacity(SETTINGS_COUNT + 2);
    for (idx, (label, value, val_style)) in rows.into_iter().enumerate() {
        let is_sel = idx == app.settings_selected;
        let bg = if is_sel { Some(COL_SEL_BG) } else { None };
        let marker = if is_sel {
            Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
        } else {
            Span::raw(" ")
        };
        let label_style = apply_bg(
            if is_sel {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_MUTED)
            },
            bg,
        );
        let fill_style = apply_bg(Style::default(), bg);
        let value_text = format!(" {value} ");
        let label_w = display_width(label);
        let val_w = display_width(&value_text);
        let gap = inner_w.saturating_sub(2 + label_w + val_w);

        let mut spans = vec![
            marker,
            Span::styled(" ", fill_style),
            Span::styled(label, label_style),
        ];
        if gap > 0 {
            spans.push(Span::styled(" ".repeat(gap), fill_style));
        }
        spans.push(Span::styled(value_text, apply_bg(val_style, bg)));
        lines.push(Line::from(spans));
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    )));
    lines.push(Line::from(hint_spans(&[
        ("↑↓", "select"),
        ("⏎/←→", "toggle"),
        ("Esc", "done"),
    ])));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_open_with_modal(frame: &mut Frame, app: &App) {
    let Some(session_idx) = app.selected_session_idx() else {
        return;
    };
    let s = &app.sessions[session_idx];
    let row_count = app.open_with_tools.len().max(1);
    let width = frame.area().width.saturating_sub(4).clamp(34, 44);
    let height = (row_count + 4) as u16;
    let popup = centered_rect(width, height, frame.area());

    let title = Line::from(vec![Span::styled(
        " Open with ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let mut lines = Vec::with_capacity(row_count + 2);
    for (idx, &tool) in app.open_with_tools.iter().enumerate() {
        let is_sel = idx == app.open_with_selected;
        let bg = if is_sel { Some(COL_SEL_BG) } else { None };
        let marker = if is_sel {
            Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
        } else {
            Span::raw(" ")
        };
        let fill_style = apply_bg(Style::default(), bg);
        let dot_style = apply_bg(Style::default().fg(tool_color(tool)), bg);
        let name_style = apply_bg(
            if is_sel {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_MUTED)
            },
            bg,
        );

        let is_orig = tool == s.tool;
        let action_label = if is_orig {
            if s.is_imported() && tool != Tool::Omp {
                "handoff"
            } else {
                "resume"
            }
        } else {
            "handoff"
        };
        let action_style = if is_sel {
            if is_orig {
                Style::default()
                    .fg(COL_ASSISTANT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_ACCENT)
            }
        } else {
            Style::default().fg(COL_DIM)
        };

        let tool_name = tool.to_string();
        let left_w = 4 + display_width(&tool_name);
        let action_text = format!(" {action_label} ");
        let action_w = display_width(&action_text);
        let gap = inner_w.saturating_sub(left_w + action_w);

        let mut spans = vec![
            marker,
            Span::styled(" ", fill_style),
            Span::styled("● ", dot_style),
            Span::styled(tool_name, name_style),
        ];
        if gap > 0 {
            spans.push(Span::styled(" ".repeat(gap), fill_style));
        }
        spans.push(Span::styled(action_text, apply_bg(action_style, bg)));
        lines.push(Line::from(spans));
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    )));
    lines.push(Line::from(hint_spans(&[
        ("↑↓", "select"),
        ("⏎", "open"),
        ("Esc", "cancel"),
    ])));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_rename_modal(frame: &mut Frame, app: &App) {
    let Some(idx) = app.selected_session_idx() else {
        return;
    };
    let s = &app.sessions[idx];
    let width = frame.area().width.saturating_sub(4).clamp(32, 64);
    let popup = centered_rect(width, 6, frame.area());

    let title = Line::from(vec![
        Span::styled(
            " Rename ",
            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("· thrdr only ", Style::default().fg(COL_DIM)),
    ]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let input_budget = inner_w.saturating_sub(3); // "❯ " + "▏"
    let mut input_line = vec![Span::styled(
        "❯ ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )];
    input_line.extend(
        app.rename_input
            .render_spans(input_budget, "reset to original title"),
    );

    let orig_line = if s.is_renamed() || app.rename_input.as_str() != s.original_title {
        let orig = truncate_width(&s.original_title, inner_w.saturating_sub(6));
        Line::from(vec![
            Span::styled("orig  ", Style::default().fg(COL_DIM)),
            Span::styled(orig, Style::default().fg(COL_DIM)),
        ])
    } else {
        Line::raw("")
    };

    let divider = Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    ));
    let hints = Line::from(hint_spans(&[
        ("⏎", "save"),
        ("^W", "reset"),
        ("Esc", "cancel"),
    ]));

    frame.render_widget(
        Paragraph::new(vec![Line::from(input_line), orig_line, divider, hints]),
        inner,
    );
}

fn render_export_modal(frame: &mut Frame, app: &App) {
    let count = app.export_targets.len();
    let s = if count == 1 { "" } else { "s" };
    let width = frame.area().width.saturating_sub(4).clamp(40, 68);
    let popup = centered_rect(width, 6, frame.area());

    let title = Line::from(vec![
        Span::styled(
            " Export ",
            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("· {count} session{s} "),
            Style::default().fg(COL_DIM),
        ),
    ]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let input_budget = inner_w.saturating_sub(3);
    let mut input_line = vec![Span::styled(
        "❯ ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )];
    input_line.extend(
        app.export_input
            .render_spans(input_budget, "~/thrdr-export.zip"),
    );

    let info_line = if let Some(err) = &app.export_error {
        Line::from(Span::styled(
            truncate_width(err, inner_w),
            Style::default().fg(Color::Red),
        ))
    } else {
        Line::from(vec![
            Span::styled("zip   ", Style::default().fg(COL_DIM)),
            Span::styled(
                truncate_width(
                    "manifest + raw logs + transcript.md",
                    inner_w.saturating_sub(6),
                ),
                Style::default().fg(COL_DIM),
            ),
        ])
    };

    let divider = Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    ));
    let hints = Line::from(hint_spans(&[
        ("⏎", "export"),
        ("^W", "clear"),
        ("Esc", "back"),
    ]));

    frame.render_widget(
        Paragraph::new(vec![Line::from(input_line), info_line, divider, hints]),
        inner,
    );
}

fn render_import_modal(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let width = area.width.saturating_sub(4).clamp(52, 80);
    let list_rows = (area.height.saturating_sub(13) as usize).clamp(3, 10);
    let popup = centered_rect(width, (list_rows + 8) as u16, area);

    let title = Line::from(vec![
        Span::styled(
            " Import ",
            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("· zip archive ", Style::default().fg(COL_DIM)),
    ]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let input_budget = inner_w.saturating_sub(3);
    let mut input_line = vec![Span::styled(
        "❯ ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )];
    input_line.extend(app.import_input.render_spans(input_budget, "~/"));

    let mut lines = Vec::with_capacity(list_rows + 6);
    lines.push(Line::from(input_line));

    if app.import_selected < app.import_scroll {
        app.import_scroll = app.import_selected;
    } else if app.import_selected >= app.import_scroll + list_rows {
        app.import_scroll = app.import_selected + 1 - list_rows;
    }
    if app.import_entries.is_empty() {
        let (msg, style) = match &app.import_list_error {
            Some(err) => (err.as_str(), Style::default().fg(Color::Red)),
            None => (
                "no .zip files or folders match",
                Style::default().fg(COL_DIM),
            ),
        };
        lines.push(Line::from(Span::styled(
            truncate_width(&format!("  {msg}"), inner_w),
            style,
        )));
    } else {
        for (idx, entry) in app
            .import_entries
            .iter()
            .enumerate()
            .skip(app.import_scroll)
            .take(list_rows)
        {
            lines.push(picker_row(entry, idx == app.import_selected, inner_w));
        }
    }
    while lines.len() < list_rows + 1 {
        lines.push(Line::default());
    }

    let divider = Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    ));

    let active_pill = Style::default()
        .fg(Color::Black)
        .bg(COL_ACCENT)
        .add_modifier(Modifier::BOLD);
    let inactive_pill = Style::default().fg(COL_DIM);
    let mode_line = match app.import_mode {
        ImportMode::Native => Line::from(vec![
            Span::styled("mode  ", Style::default().fg(COL_DIM)),
            Span::styled(" native (agy → handoff) ", active_pill),
            Span::raw("  "),
            Span::styled("archive only", inactive_pill),
        ]),
        ImportMode::ArchiveOnly => Line::from(vec![
            Span::styled("mode  ", Style::default().fg(COL_DIM)),
            Span::styled("native (agy → handoff)", inactive_pill),
            Span::raw("  "),
            Span::styled(" archive only ", active_pill),
        ]),
    };

    let info_line = if let Some(err) = &app.import_error {
        Line::from(Span::styled(
            truncate_width(err, inner_w),
            Style::default().fg(Color::Red),
        ))
    } else {
        Line::from(Span::styled(
            truncate_width("never overwrites existing sessions", inner_w),
            Style::default().fg(COL_DIM),
        ))
    };

    let hints = Line::from(hint_spans(&[
        ("⏎", "open"),
        ("↑↓", "pick"),
        ("⌫", "up"),
        ("Tab", "mode"),
        ("Esc", "cancel"),
    ]));

    lines.push(divider.clone());
    lines.push(mode_line);
    lines.push(info_line);
    lines.push(divider);
    lines.push(hints);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// One chooser row: folders in blue with a trailing `/`, archives with size and modified time.
fn picker_row(entry: &PickerEntry, is_sel: bool, width: usize) -> Line<'static> {
    let bg = is_sel.then_some(COL_SEL_BG);
    let marker = if is_sel {
        Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
    } else {
        Span::raw(" ")
    };
    let (label, color) = match entry.kind {
        PickerKind::Parent => ("../".to_string(), COL_HEADING),
        PickerKind::Dir => (format!("{}/", entry.name), COL_HEADING),
        PickerKind::Zip if is_sel => (entry.name.clone(), Color::White),
        PickerKind::Zip => (entry.name.clone(), COL_MUTED),
    };
    let detail = if entry.kind == PickerKind::Zip {
        let size = transfer::format_bytes(entry.size);
        match entry.modified {
            Some(t) if width >= 64 => {
                let when = DateTime::<Local>::from(t).format("%Y-%m-%d %H:%M");
                format!("{size}  {when} ")
            }
            _ => format!("{size} "),
        }
    } else {
        String::new()
    };
    let detail_w = display_width(&detail);
    let name = truncate_width(&label, width.saturating_sub(3 + detail_w));
    let gap = width.saturating_sub(2 + display_width(&name) + detail_w);
    let mut name_style = apply_bg(Style::default().fg(color), bg);
    if is_sel {
        name_style = name_style.add_modifier(Modifier::BOLD);
    }
    Line::from(vec![
        marker,
        Span::styled(" ", apply_bg(Style::default(), bg)),
        Span::styled(name, name_style),
        Span::styled(" ".repeat(gap), apply_bg(Style::default(), bg)),
        Span::styled(detail, apply_bg(Style::default().fg(COL_DIM), bg)),
    ])
}

fn render_tag_modal(frame: &mut Frame, app: &mut App) {
    let Some(idx) = app.selected_session_idx() else {
        return;
    };
    let items = app.tag_modal_items();
    let max_list_rows = frame.area().height.saturating_sub(10).clamp(1, 8) as usize;
    let visible_rows = items.len().clamp(1, max_list_rows);
    let height = (visible_rows + 6) as u16;
    let width = frame.area().width.saturating_sub(4).clamp(36, 58);
    let popup = centered_rect(width, height, frame.area());

    let title = Line::from(vec![Span::styled(
        " Tags ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let input_budget = inner_w.saturating_sub(3);
    let mut input_line = vec![Span::styled(
        "❯ ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )];
    input_line.extend(
        app.tag_input
            .render_spans(input_budget, "add or filter tags…"),
    );

    let divider = Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    ));

    let mut lines = Vec::with_capacity(visible_rows + 4);
    lines.push(Line::from(input_line));
    lines.push(divider.clone());

    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            "Type a tag name and press ⏎",
            Style::default().fg(COL_DIM),
        )));
    } else {
        app.tag_selected = app.tag_selected.min(items.len() - 1);
        if app.tag_selected < app.tag_scroll {
            app.tag_scroll = app.tag_selected;
        } else if app.tag_selected >= app.tag_scroll + visible_rows {
            app.tag_scroll = app.tag_selected + 1 - visible_rows;
        }

        let start = app.tag_scroll;
        let end = (start + visible_rows).min(items.len());
        let session_tags = &app.sessions[idx].tags;

        for (offset, item) in items[start..end].iter().enumerate() {
            let row_idx = start + offset;
            let is_sel = row_idx == app.tag_selected;
            let bg = if is_sel { Some(COL_SEL_BG) } else { None };
            let bg_fill = apply_bg(Style::default(), bg);
            let marker = if is_sel {
                Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
            } else {
                Span::raw(" ")
            };

            let active_color = match item {
                TagModalItem::Create(_) => app.new_tag_color,
                TagModalItem::Existing(name) => app.meta.tag_color(name),
            };
            let swatch = if is_sel {
                color_swatch_spans(active_color, bg)
            } else {
                Vec::new()
            };
            let swatch_w: usize = swatch.iter().map(|sp| display_width(&sp.content)).sum();
            let name_budget = inner_w.saturating_sub(4 + swatch_w + usize::from(swatch_w > 0) * 2);

            let mut row_spans = vec![marker];
            let left_w = match item {
                TagModalItem::Create(name) => {
                    let pill = format!(" {} ", truncate_width(name, name_budget.saturating_sub(2)));
                    let w = 3 + display_width(&pill);
                    row_spans.push(Span::styled(
                        " + ",
                        apply_bg(
                            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
                            bg,
                        ),
                    ));
                    row_spans.push(Span::styled(
                        pill,
                        Style::default()
                            .fg(Color::Black)
                            .bg(active_color.to_ratatui())
                            .add_modifier(Modifier::BOLD),
                    ));
                    w
                }
                TagModalItem::Existing(name) => {
                    let assigned = session_tags.iter().any(|t| t == name);
                    if assigned {
                        let pill =
                            format!(" {} ", truncate_width(name, name_budget.saturating_sub(2)));
                        let w = 3 + display_width(&pill);
                        row_spans.push(Span::styled(
                            " ✓ ",
                            apply_bg(
                                Style::default()
                                    .fg(COL_ASSISTANT)
                                    .add_modifier(Modifier::BOLD),
                                bg,
                            ),
                        ));
                        row_spans.push(Span::styled(
                            pill,
                            Style::default()
                                .fg(Color::Black)
                                .bg(active_color.to_ratatui())
                                .add_modifier(Modifier::BOLD),
                        ));
                        w
                    } else {
                        let label =
                            format!("#{}", truncate_width(name, name_budget.saturating_sub(1)));
                        let w = 3 + display_width(&label);
                        row_spans.push(Span::styled(
                            " · ",
                            apply_bg(Style::default().fg(COL_DIM), bg),
                        ));
                        row_spans.push(Span::styled(
                            label,
                            apply_bg(Style::default().fg(active_color.to_ratatui()), bg),
                        ));
                        w
                    }
                }
            };

            let pad = inner_w.saturating_sub(1 + left_w + swatch_w);
            if pad > 0 {
                row_spans.push(Span::styled(" ".repeat(pad), bg_fill));
            }
            row_spans.extend(swatch);
            lines.push(Line::from(row_spans));
        }
    }

    lines.push(divider);
    let hint_pairs: &[(&str, &str)] = match items.get(app.tag_selected) {
        Some(TagModalItem::Create(_)) => &[("⏎", "create"), ("←→", "color"), ("Esc", "clear")],
        Some(TagModalItem::Existing(_)) => &[
            ("⏎", "toggle"),
            ("←→", "color"),
            ("^D", "delete"),
            ("Esc", "done"),
        ],
        None => &[("⏎", "create"), ("Esc", "close")],
    };
    lines.push(Line::from(hint_spans(hint_pairs)));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_group_modal(frame: &mut Frame, app: &mut App) {
    let items = app.group_modal_items();
    let max_list_rows = frame.area().height.saturating_sub(10).clamp(1, 8) as usize;
    let visible_rows = items.len().clamp(1, max_list_rows);
    let height = (visible_rows + 6) as u16;
    let width = frame.area().width.saturating_sub(4).clamp(36, 54);
    let popup = centered_rect(width, height, frame.area());

    let title = Line::from(vec![Span::styled(
        " Groups ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let input_budget = inner_w.saturating_sub(3);
    let mut input_line = vec![Span::styled(
        "❯ ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )];
    input_line.extend(
        app.group_input
            .render_spans(input_budget, "add or select group…"),
    );

    let divider = Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    ));

    let mut lines = Vec::with_capacity(visible_rows + 4);
    lines.push(Line::from(input_line));
    lines.push(divider.clone());

    let current_group = app
        .selected_session_idx()
        .and_then(|idx| app.sessions[idx].group.clone());

    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            "Type a group name and press ⏎",
            Style::default().fg(COL_DIM),
        )));
    } else {
        app.group_selected = app.group_selected.min(items.len() - 1);
        if app.group_selected < app.group_scroll {
            app.group_scroll = app.group_selected;
        } else if app.group_selected >= app.group_scroll + visible_rows {
            app.group_scroll = app.group_selected + 1 - visible_rows;
        }

        let start = app.group_scroll;
        let end = (start + visible_rows).min(items.len());

        for (offset, item) in items[start..end].iter().enumerate() {
            let row_idx = start + offset;
            let is_sel = row_idx == app.group_selected;
            let bg = if is_sel { Some(COL_SEL_BG) } else { None };
            let bg_fill = apply_bg(Style::default(), bg);
            let marker = if is_sel {
                Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
            } else {
                Span::raw(" ")
            };

            let mut row_spans = vec![marker];
            let (left_w, right_span) = match item {
                GroupModalItem::Create(name) => {
                    let label = truncate_width(name, inner_w.saturating_sub(14));
                    let w = 3 + display_width(&label);
                    row_spans.push(Span::styled(
                        " + ",
                        apply_bg(
                            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
                            bg,
                        ),
                    ));
                    row_spans.push(Span::styled(
                        label,
                        apply_bg(
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                            bg,
                        ),
                    ));
                    let right =
                        Span::styled(" new ", apply_bg(Style::default().fg(COL_ACCENT), bg));
                    (w, Some(right))
                }
                GroupModalItem::Existing(name) => {
                    let assigned = current_group
                        .as_deref()
                        .is_some_and(|g| g.eq_ignore_ascii_case(name));
                    let count_str = format!(" {} ", app.count_sessions_in_group(Some(name)));
                    let count_w = display_width(&count_str);
                    let label = truncate_width(name, inner_w.saturating_sub(6 + count_w));
                    let w = 3 + display_width(&label);
                    if assigned {
                        row_spans.push(Span::styled(
                            " ✓ ",
                            apply_bg(
                                Style::default()
                                    .fg(COL_ASSISTANT)
                                    .add_modifier(Modifier::BOLD),
                                bg,
                            ),
                        ));
                        row_spans.push(Span::styled(
                            label,
                            apply_bg(
                                Style::default()
                                    .fg(Color::White)
                                    .add_modifier(Modifier::BOLD),
                                bg,
                            ),
                        ));
                    } else {
                        row_spans.push(Span::styled("   ", bg_fill));
                        row_spans.push(Span::styled(
                            label,
                            apply_bg(
                                Style::default().fg(if is_sel { Color::White } else { COL_MUTED }),
                                bg,
                            ),
                        ));
                    }
                    let right = Span::styled(count_str, apply_bg(Style::default().fg(COL_DIM), bg));
                    (w, Some(right))
                }
                GroupModalItem::Ungrouped => {
                    let label = "Remove from group";
                    let w = 3 + display_width(label);
                    row_spans.push(Span::styled(
                        " × ",
                        apply_bg(Style::default().fg(COL_DIM), bg),
                    ));
                    row_spans.push(Span::styled(
                        label,
                        apply_bg(
                            Style::default().fg(if is_sel { COL_MUTED } else { COL_DIM }),
                            bg,
                        ),
                    ));
                    (w, None)
                }
            };

            let right_w = right_span
                .as_ref()
                .map(|sp| display_width(&sp.content))
                .unwrap_or(0);
            let pad = inner_w.saturating_sub(1 + left_w + right_w);
            if pad > 0 {
                row_spans.push(Span::styled(" ".repeat(pad), bg_fill));
            }
            if let Some(right) = right_span {
                row_spans.push(right);
            }
            lines.push(Line::from(row_spans));
        }
    }

    lines.push(divider);
    let hint_pairs: &[(&str, &str)] = match items.get(app.group_selected) {
        Some(GroupModalItem::Create(_)) => &[("⏎", "create"), ("Esc", "clear")],
        Some(GroupModalItem::Existing(_)) => &[("⏎", "assign"), ("^D", "delete"), ("Esc", "done")],
        Some(GroupModalItem::Ungrouped) => &[("⏎", "remove"), ("Esc", "done")],
        None => &[("⏎", "create"), ("Esc", "close")],
    };
    lines.push(Line::from(hint_spans(hint_pairs)));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_keybinds_modal(frame: &mut Frame, app: &mut App) {
    let actions = KeyAction::ALL;
    let max_rows = frame.area().height.saturating_sub(10).clamp(4, 15) as usize;
    let visible_rows = actions.len().min(max_rows);
    let extra_err = usize::from(app.keybinds_error.is_some());
    let height = (visible_rows + 4 + extra_err) as u16;
    let width = frame.area().width.saturating_sub(4).clamp(46, 62);
    let popup = centered_rect(width, height, frame.area());

    let title = Line::from(vec![
        Span::styled(
            " Keybindings ",
            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("· customize ", Style::default().fg(COL_DIM)),
    ]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    if app.keybinds_selected < app.keybinds_scroll {
        app.keybinds_scroll = app.keybinds_selected;
    } else if app.keybinds_selected >= app.keybinds_scroll + visible_rows {
        app.keybinds_scroll = app.keybinds_selected + 1 - visible_rows;
    }

    let start = app.keybinds_scroll;
    let end = (start + visible_rows).min(actions.len());
    let mut lines = Vec::with_capacity(visible_rows + 3);

    for (offset, &action) in actions[start..end].iter().enumerate() {
        let row_idx = start + offset;
        let is_sel = row_idx == app.keybinds_selected;
        let bg = if is_sel { Some(COL_SEL_BG) } else { None };
        let fill = apply_bg(Style::default(), bg);
        let marker = if is_sel {
            Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
        } else {
            Span::raw(" ")
        };

        let (key_text, key_style) = if is_sel && app.keybinds_capturing {
            (
                " press key… ".to_string(),
                Style::default()
                    .fg(Color::Black)
                    .bg(COL_STAR)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            let label = format!(" {} ", app.settings.keybinds.label(action));
            let style = if app.settings.keybinds.is_customized(action) {
                apply_bg(
                    Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
                    bg,
                )
            } else {
                apply_bg(
                    Style::default().fg(if is_sel { Color::White } else { COL_DIM }),
                    bg,
                )
            };
            (label, style)
        };

        let key_w = display_width(&key_text);
        let label_budget = inner_w.saturating_sub(3 + key_w);
        let action_label = truncate_width(action.label(), label_budget);
        let label_w = display_width(&action_label);
        let gap = inner_w.saturating_sub(2 + label_w + key_w);

        let label_style = apply_bg(
            if is_sel {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(COL_MUTED)
            },
            bg,
        );

        let mut spans = vec![
            marker,
            Span::styled(" ", fill),
            Span::styled(action_label, label_style),
        ];
        if gap > 0 {
            spans.push(Span::styled(" ".repeat(gap), fill));
        }
        spans.push(Span::styled(key_text, key_style));
        lines.push(Line::from(spans));
    }

    if let Some(err) = &app.keybinds_error {
        lines.push(Line::from(Span::styled(
            truncate_width(err, inner_w),
            Style::default().fg(Color::Red),
        )));
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    )));
    let hint_pairs: &[(&str, &str)] = if app.keybinds_capturing {
        &[("press key", "bind"), ("Esc", "cancel")]
    } else {
        &[
            ("⏎", "rebind"),
            ("r", "reset"),
            ("^W", "reset all"),
            ("Esc", "back"),
        ]
    };
    lines.push(Line::from(hint_spans(hint_pairs)));

    frame.render_widget(Paragraph::new(lines), inner);

    if actions.len() > visible_rows {
        let max_scroll = actions.len().saturating_sub(visible_rows);
        let mut sb_state = ScrollbarState::new(max_scroll + 1).position(app.keybinds_scroll);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(Style::default().fg(Color::Indexed(237)))
            .thumb_style(Style::default().fg(COL_DIM));
        let sb_area = Rect {
            x: popup.x + popup.width.saturating_sub(1),
            y: popup.y + 1,
            width: 1,
            height: visible_rows as u16,
        };
        frame.render_stateful_widget(scrollbar, sb_area, &mut sb_state);
    }
}

fn render_help_modal(frame: &mut Frame, app: &mut App) {
    let kb = &app.settings.keybinds;
    let sections: Vec<(&str, Vec<(String, &'static str)>)> = vec![
        (
            "Navigation",
            vec![
                ("↑↓ / ^j ^k".to_string(), "Move selection"),
                ("⏎".to_string(), "Resume session"),
                (
                    format!("⇧⏎ / {}", kb.label(KeyAction::OpenWith)),
                    KeyAction::OpenWith.label(),
                ),
                ("Alt+jk / Alt+↑↓".to_string(), "Scroll preview"),
                ("Esc".to_string(), "Clear search / filters / quit"),
            ],
        ),
        (
            "Organize",
            vec![
                (kb.label(KeyAction::Star), KeyAction::Star.label()),
                (kb.label(KeyAction::Tags), KeyAction::Tags.label()),
                (kb.label(KeyAction::Groups), KeyAction::Groups.label()),
                (kb.label(KeyAction::Rename), KeyAction::Rename.label()),
                (kb.label(KeyAction::Export), KeyAction::Export.label()),
            ],
        ),
        (
            "Filter & Search",
            vec![
                (
                    kb.label(KeyAction::ToolFilter),
                    KeyAction::ToolFilter.label(),
                ),
                (kb.label(KeyAction::TagFilter), KeyAction::TagFilter.label()),
                (
                    kb.label(KeyAction::StarFilter),
                    KeyAction::StarFilter.label(),
                ),
                ("Alt+hl / Alt+1-9".to_string(), "Switch group tab"),
                (kb.label(KeyAction::Folders), KeyAction::Folders.label()),
                (
                    kb.label(KeyAction::TimeFilter),
                    KeyAction::TimeFilter.label(),
                ),
                (
                    kb.label(KeyAction::FindInSession),
                    KeyAction::FindInSession.label(),
                ),
                (
                    kb.label(KeyAction::ClearQuery),
                    KeyAction::ClearQuery.label(),
                ),
                (
                    "\"...\" / AND / OR".to_string(),
                    "Exact phrase & logic (&&, ||)",
                ),
            ],
        ),
        (
            "App",
            vec![
                (kb.label(KeyAction::Settings), KeyAction::Settings.label()),
                (
                    format!("? / {}", kb.label(KeyAction::Help)),
                    KeyAction::Help.label(),
                ),
                ("^C".to_string(), "Quit"),
            ],
        ),
    ];

    let mut content: Vec<Line> = Vec::new();
    for (s_idx, (heading, entries)) in sections.into_iter().enumerate() {
        if s_idx > 0 {
            content.push(Line::raw(""));
        }
        content.push(Line::from(Span::styled(
            heading.to_string(),
            Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
        )));
        for (key, desc) in entries {
            let key_w = display_width(&key);
            let pad = 18usize.saturating_sub(key_w).max(2);
            content.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    key,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" ".repeat(pad)),
                Span::styled(desc.to_string(), Style::default().fg(COL_MUTED)),
            ]));
        }
    }

    let max_body = frame.area().height.saturating_sub(8).clamp(6, 28) as usize;
    let body_rows = content.len().min(max_body);
    let height = (body_rows + 4) as u16;
    let width = frame.area().width.saturating_sub(4).clamp(44, 60);
    let popup = centered_rect(width, height, frame.area());

    let title = Line::from(vec![Span::styled(
        " Keybindings ",
        Style::default().fg(COL_ACCENT).add_modifier(Modifier::BOLD),
    )]);
    let block = pane_block(title, true);
    let inner = block.inner(popup);
    let inner_w = inner.width as usize;

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let max_scroll = content.len().saturating_sub(body_rows);
    app.help_scroll = app.help_scroll.min(max_scroll);

    let mut lines: Vec<Line> = content
        .into_iter()
        .skip(app.help_scroll)
        .take(body_rows)
        .collect();
    lines.push(Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(COL_BORDER),
    )));
    lines.push(Line::from(hint_spans(&[
        ("↑↓", "scroll"),
        ("Esc / ?", "close"),
    ])));

    frame.render_widget(Paragraph::new(lines), inner);

    if max_scroll > 0 {
        let mut sb_state = ScrollbarState::new(max_scroll + 1).position(app.help_scroll);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(Style::default().fg(Color::Indexed(237)))
            .thumb_style(Style::default().fg(COL_DIM));
        let sb_area = Rect {
            x: popup.x + popup.width.saturating_sub(1),
            y: popup.y + 1,
            width: 1,
            height: body_rows as u16,
        };
        frame.render_stateful_widget(scrollbar, sb_area, &mut sb_state);
    }
}

fn color_swatch_spans(active: TagColor, bg: Option<Color>) -> Vec<Span<'static>> {
    let mut spans = Vec::with_capacity(TagColor::ALL.len() * 3);
    let bracket_style = apply_bg(Style::default().fg(COL_MUTED), bg);
    let sep_style = apply_bg(Style::default(), bg);
    for (i, &c) in TagColor::ALL.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" ", sep_style));
        }
        if c == active {
            spans.push(Span::styled("[", bracket_style));
            spans.push(Span::styled(
                "●",
                apply_bg(
                    Style::default()
                        .fg(c.to_ratatui())
                        .add_modifier(Modifier::BOLD),
                    bg,
                ),
            ));
            spans.push(Span::styled("]", bracket_style));
        } else {
            spans.push(Span::styled(
                "•",
                apply_bg(Style::default().fg(c.to_ratatui()), bg),
            ));
        }
    }
    spans
}

fn hint_spans(pairs: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut spans = Vec::with_capacity(pairs.len() * 3);
    for (i, (key, desc)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(
            (*key).to_string(),
            Style::default().fg(COL_MUTED).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {desc}"),
            Style::default().fg(COL_DIM),
        ));
    }
    spans
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

fn tool_color(tool: Tool) -> Color {
    match tool {
        Tool::Claude => Color::Yellow,
        Tool::Codex => Color::Green,
        Tool::Agy => Color::Cyan,
        Tool::Omp => Color::Magenta,
    }
}

fn border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(COL_BORDER_FOCUS)
    } else {
        Style::default().fg(COL_BORDER)
    }
}

fn apply_bg(style: Style, bg: Option<Color>) -> Style {
    match bg {
        Some(c) => style.bg(c),
        None => style,
    }
}

fn match_style() -> Style {
    Style::default()
        .fg(Color::White)
        .bg(COL_MATCH_BG)
        .add_modifier(Modifier::BOLD)
}

fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn truncate_width(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(text) <= max_cols {
        return text.to_string();
    }
    let limit = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut cols = 0;
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        let ch_w = display_width(ch.encode_utf8(&mut buf));
        if cols + ch_w > limit {
            break;
        }
        out.push(ch);
        cols += ch_w;
    }
    out.push('…');
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    truncate_width(text, max_chars)
}

/// Render inline markdown (`**bold**` and `` `code` ``) with red search highlights layered on top.
fn render_markdown_spans(text: &str, query: &ParsedQuery, base_style: Style) -> Vec<Span<'static>> {
    let raw: Vec<char> = text.chars().collect();
    let mut plain: Vec<char> = Vec::with_capacity(raw.len());
    let mut kinds: Vec<InlineKind> = Vec::with_capacity(raw.len());

    let mut i = 0;
    let mut bold = false;
    let mut code = false;

    while i < raw.len() {
        if raw[i] == '`' {
            // Only toggle inline code if a matching closing backtick exists ahead (or we're closing).
            if code || raw[i + 1..].contains(&'`') {
                code = !code;
                i += 1;
                continue;
            }
        }
        if !code && i + 1 < raw.len() && raw[i] == '*' && raw[i + 1] == '*' {
            let has_close = raw[i + 2..].windows(2).any(|w| w == ['*', '*']);
            if bold || has_close {
                bold = !bold;
                i += 2;
                continue;
            }
        }
        plain.push(raw[i]);
        kinds.push(if code {
            InlineKind::Code
        } else if bold {
            InlineKind::Bold
        } else {
            InlineKind::Normal
        });
        i += 1;
    }

    if plain.is_empty() {
        return vec![Span::raw("")];
    }

    let matched = if query.is_empty() {
        vec![false; plain.len()]
    } else {
        let lower: Vec<char> = plain
            .iter()
            .map(|&c| c.to_lowercase().next().unwrap_or(c))
            .collect();
        mark_query_matches(&lower, query, false)
    };

    let hi = match_style();
    let bold_style = base_style.fg(Color::White).add_modifier(Modifier::BOLD);
    let inline_code_style = Style::default().fg(Color::Yellow).bg(COL_SEL_BG);

    let mut spans = Vec::new();
    let mut idx = 0;
    while idx < plain.len() {
        let m = matched[idx];
        let k = kinds[idx];
        let mut end = idx + 1;
        while end < plain.len() && matched[end] == m && kinds[end] == k {
            end += 1;
        }
        let chunk: String = plain[idx..end].iter().collect();
        let style = if m {
            hi
        } else {
            match k {
                InlineKind::Normal => base_style,
                InlineKind::Bold => bold_style,
                InlineKind::Code => inline_code_style,
            }
        };
        spans.push(Span::styled(chunk, style));
        idx = end;
    }
    spans
}

/// Split `text` into spans with matched search terms highlighted in red.
/// Uses char-level indexing so multi-byte Unicode (umlauts, emojis) never panics.
fn highlight_spans(
    text: &str,
    query: &ParsedQuery,
    base_style: Style,
    allow_fuzzy: bool,
) -> Vec<Span<'static>> {
    if query.is_empty() || text.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars
        .iter()
        .map(|&c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let matched = mark_query_matches(&lower, query, allow_fuzzy);

    let hi = match_style();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let is_hi = matched[i];
        let mut j = i + 1;
        while j < chars.len() && matched[j] == is_hi {
            j += 1;
        }
        let chunk: String = chars[i..j].iter().collect();
        spans.push(Span::styled(chunk, if is_hi { hi } else { base_style }));
        i = j;
    }
    spans
}

fn mark_query_matches(lower: &[char], query: &ParsedQuery, allow_fuzzy: bool) -> Vec<bool> {
    let mut matched = vec![false; lower.len()];
    if let Some(phrase) = &query.plain_phrase {
        mark_exact(lower, &phrase.chars().collect::<Vec<_>>(), &mut matched);
    }

    for atom in &query.atoms {
        let needle: Vec<char> = atom.text_lc.chars().collect();
        if needle.is_empty() || needle.len() > lower.len() {
            continue;
        }
        let found_exact = mark_exact(lower, &needle, &mut matched);
        if !found_exact
            && allow_fuzzy
            && !atom.exact
            && let Some(positions) = search::fuzzy_positions(lower, &needle)
        {
            for pos in positions {
                matched[pos] = true;
            }
        }
    }
    matched
}

fn mark_exact(lower: &[char], needle: &[char], matched: &mut [bool]) -> bool {
    if needle.is_empty() || needle.len() > lower.len() {
        return false;
    }
    let mut found = false;
    for start in 0..=lower.len() - needle.len() {
        if lower[start..start + needle.len()] == needle[..] {
            for flag in &mut matched[start..start + needle.len()] {
                *flag = true;
            }
            found = true;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_exact_and_unicode_matches_in_red() {
        let query = ParsedQuery::parse("kredit");
        let spans = highlight_spans("Änderung Kreditrate", &query, Style::default(), false);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content, "Änderung ");
        assert_eq!(spans[1].content, "Kredit");
        assert_eq!(spans[1].style.bg, Some(COL_MATCH_BG));
        assert_eq!(spans[2].content, "rate");
    }

    #[test]
    fn highlights_full_phrase_continuously() {
        let query = ParsedQuery::parse("for example");
        let spans = highlight_spans("use this for example here", &query, Style::default(), false);
        assert_eq!(spans[1].content, "for example");
        assert_eq!(spans[1].style.bg, Some(COL_MATCH_BG));
    }

    #[test]
    fn highlights_quoted_phrase_without_fuzzy_and_skips_boolean_operators() {
        let query = ParsedQuery::parse("\"for example\" OR \"flsk\"");
        let spans = highlight_spans("Flask for example", &query, Style::default(), true);
        // "Flask" must NOT fuzzy-highlight for quoted "flsk", and "OR" is not highlighted.
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "Flask ");
        assert_eq!(spans[0].style.bg, None);
        assert_eq!(spans[1].content, "for example");
        assert_eq!(spans[1].style.bg, Some(COL_MATCH_BG));
    }

    #[test]
    fn renders_inline_markdown_with_search_highlight() {
        let query = ParsedQuery::parse("graph");
        let spans = render_markdown_spans("**Problem:** color `graph` G", &query, Style::default());
        let full: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(full, "Problem: color graph G");
        assert!(
            spans
                .iter()
                .any(|s| s.content == "graph" && s.style.bg == Some(COL_MATCH_BG))
        );
    }

    #[test]
    fn scrolls_to_exact_wrapped_row_of_matched_line() {
        let msgs = vec![
            PreviewMessage {
                is_user: true,
                text: "intro line one\nintro line two".to_string(),
            },
            PreviewMessage {
                is_user: false,
                text: "a long paragraph that wraps cleanly across narrow columns before the target shows up\nexact target line for example right here".to_string(),
            },
        ];
        let wrapped = WrappedPreview::build(0, &msgs, 25);
        let query = ParsedQuery::parse("for example");
        let row = wrapped
            .find_row_for_loc(
                MatchLoc {
                    msg_idx: 1,
                    line_idx: 1,
                },
                &query,
            )
            .expect("should find exact row");
        assert!(wrapped.rows[row].text.contains("example"));
    }

    #[test]
    fn finds_and_cycles_matches_within_session() {
        let msgs = vec![
            PreviewMessage {
                is_user: true,
                text: "first foo line\nsecond bar line".to_string(),
            },
            PreviewMessage {
                is_user: false,
                text: "another foo bar match here".to_string(),
            },
        ];
        let wrapped = WrappedPreview::build(0, &msgs, 40);
        let rows = wrapped.find_all_rows(&ParsedQuery::parse("foo"));
        assert_eq!(rows.len(), 2);
        assert!(wrapped.rows[rows[0]].text.contains("first foo"));
        assert!(wrapped.rows[rows[1]].text.contains("another foo"));

        let exact_phrase_rows = wrapped.find_all_rows(&ParsedQuery::parse("\"foo bar\""));
        assert_eq!(exact_phrase_rows.len(), 1);
        assert!(wrapped.rows[exact_phrase_rows[0]].text.contains("foo bar"));

        let or_rows = wrapped.find_all_rows(&ParsedQuery::parse("first OR second"));
        assert_eq!(or_rows.len(), 2);
    }

    fn sample_app(title: &str, test_id: &str) -> App {
        let s = Session::new(
            "1".to_string(),
            Tool::Claude,
            title.to_string(),
            None,
            None,
            PathBuf::from("/tmp/s.jsonl"),
            vec![PreviewMessage {
                is_user: true,
                text: "hello".to_string(),
            }],
        );
        let meta_path = std::env::temp_dir().join(format!(
            "thrdr-test-meta-{}-{test_id}.json",
            std::process::id()
        ));
        let settings_path = std::env::temp_dir().join(format!(
            "thrdr-test-cfg-{}-{test_id}.json",
            std::process::id()
        ));
        App::new(RunOptions {
            sessions: vec![s],
            home: PathBuf::from("/tmp"),
            initial_query: String::new(),
            initial_tool: None,
            initial_tag: None,
            initial_group: None,
            initial_starred: false,
            meta: MetaStore::default(),
            meta_path,
            settings: Settings::default(),
            settings_path,
        })
    }

    #[test]
    fn ctrl_slash_unix_encoding_enters_preview_search() {
        let mut app = sample_app("Test", "ctrl_slash");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::PreviewSearch);
    }

    #[test]
    fn rename_modal_updates_and_resets_session_title() {
        let mut app = sample_app("Original title", "rename");
        let _ = std::fs::remove_file(&app.meta_path);

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::RenameModal);
        assert_eq!(app.rename_input.as_str(), "Original title");

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        for c in "Custom label".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.focus, Focus::Sessions);
        assert_eq!(app.sessions[0].title, "Custom label");
        assert_eq!(app.sessions[0].original_title, "Original title");
        assert!(app.sessions[0].is_renamed());

        // Clearing via Ctrl+W + Enter reverts to original title cleanly.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].title, "Original title");
        assert!(!app.sessions[0].is_renamed());
        let _ = std::fs::remove_file(&app.meta_path);
    }

    #[test]
    fn tag_modal_creates_recolors_toggles_and_filters() {
        let mut app = sample_app("API debug", "tags");
        let _ = std::fs::remove_file(&app.meta_path);

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::TagModal);

        for c in "backend".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        let start_color = app.new_tag_color;
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.new_tag_color, start_color.step(1));

        // Create & assign
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].tags, vec!["backend"]);
        assert_eq!(app.meta.tag_color("backend"), start_color.step(1));

        // Recolor existing tag live
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.meta.tag_color("backend"), start_color.step(2));

        // Toggle off, then back on, then close
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.sessions[0].tags.is_empty());
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        );
        assert_eq!(app.sessions[0].tags, vec!["backend"]);
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);

        // Shift+Tab cycles tag filter (both legacy BackTab and Kitty Tab+SHIFT)
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        assert_eq!(app.filters.tag.as_deref(), Some("backend"));
        assert_eq!(app.hits.len(), 1);
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
        assert_eq!(app.filters.tag, None);
        let _ = std::fs::remove_file(&app.meta_path);
    }

    #[test]
    fn settings_modal_toggles_and_persists() {
        let mut app = sample_app("Main", "settings");
        let _ = std::fs::remove_file(&app.settings_path);

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::SettingsModal);

        // Move to Default tool (index 1) and cycle right -> Claude
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.settings.default_tool, Some(Tool::Claude));
        assert_eq!(app.filters.tool, Some(Tool::Claude));

        // Move to Show resume command (index 3) and toggle off
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.settings.show_resume_cmd);

        // Move to Pin starred sessions (index 4) and toggle off
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(app.settings.pin_starred);
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.settings.pin_starred);
        assert!(!app.filters.pin_starred);

        let loaded = Settings::load(&app.settings_path);
        assert_eq!(loaded.default_tool, Some(Tool::Claude));
        assert!(!loaded.show_resume_cmd);
        assert!(!loaded.pin_starred);

        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);
        let _ = std::fs::remove_file(&app.settings_path);
    }

    #[test]
    fn ctrl_e_select_mode_export_and_import_flow() {
        let base = std::env::temp_dir().join(format!("thrdr-tui-transfer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src_home = base.join("src");
        let dst_home = base.join("dst");
        std::fs::create_dir_all(&src_home).unwrap();
        std::fs::create_dir_all(&dst_home).unwrap();

        let raw1 = src_home.join("c1.jsonl");
        let raw2 = src_home.join("c2.jsonl");
        std::fs::write(
            &raw1,
            "{\"type\":\"user\",\"sessionId\":\"c1\",\"cwd\":\"/tmp/p\",\"timestamp\":\"2026-11-15T10:30:00Z\",\"message\":{\"role\":\"user\",\"content\":\"First thread\"}}\n",
        )
        .unwrap();
        std::fs::write(
            &raw2,
            "{\"type\":\"user\",\"sessionId\":\"c2\",\"cwd\":\"/tmp/p\",\"timestamp\":\"2026-11-15T10:31:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Second thread\"}}\n",
        )
        .unwrap();

        let s1 = Session::new(
            "c1".to_string(),
            Tool::Claude,
            "First thread".to_string(),
            Some("/tmp/p".to_string()),
            None,
            raw1,
            vec![PreviewMessage {
                is_user: true,
                text: "First thread".to_string(),
            }],
        );
        let s2 = Session::new(
            "c2".to_string(),
            Tool::Claude,
            "Second thread".to_string(),
            Some("/tmp/p".to_string()),
            None,
            raw2,
            vec![PreviewMessage {
                is_user: true,
                text: "Second thread".to_string(),
            }],
        );

        let mut app = App::new(RunOptions {
            sessions: vec![s1, s2],
            home: src_home.clone(),
            initial_query: String::new(),
            initial_tool: None,
            initial_tag: None,
            initial_group: None,
            initial_starred: false,
            meta: MetaStore::default(),
            meta_path: src_home.join(".local/share/thrdr/meta.json"),
            settings: Settings::default(),
            settings_path: src_home.join(".config/thrdr/config.json"),
        });

        // Ctrl+E enters SelectMode
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::SelectMode);
        assert_eq!(app.selected, 0);
        assert!(app.marked.is_empty());

        // Space toggles current row without advancing cursor
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        );
        assert_eq!(app.marked.len(), 1);
        assert_eq!(app.selected, 0);

        // 'a' marks all filtered hits, pressing 'a' again unmarks all
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert_eq!(app.marked.len(), 2);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert!(app.marked.is_empty());

        // Enter with 0 marked opens ExportModal for the highlighted session
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::ExportModal);
        assert_eq!(app.export_targets.len(), 1);
        assert!(app.export_input.as_str().starts_with("~/thrdr-export-"));
        assert!(app.export_input.as_str().ends_with(".zip"));

        // Left/Right arrow keys move cursor for mid-string editing in ExportModal
        for _ in 0..4 {
            handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
        );
        assert!(app.export_input.as_str().ends_with("-1.zip"));

        // Esc returns to SelectMode, then select all and export to a temp zip
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::SelectMode);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.export_targets.len(), 2);

        let out_zip = base.join("out.zip");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        for c in out_zip.to_string_lossy().chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);
        assert!(out_zip.is_file());
        assert!(
            app.status_msg
                .as_ref()
                .is_some_and(|(m, err)| !*err && m.contains("Exported 2 sessions"))
        );

        // On an empty destination app, Ctrl+E -> i opens ImportModal, Tab toggles mode, Enter imports live
        let mut dst_app = App::new(RunOptions {
            sessions: Vec::new(),
            home: dst_home.clone(),
            initial_query: String::new(),
            initial_tool: None,
            initial_tag: None,
            initial_group: None,
            initial_starred: false,
            meta: MetaStore::default(),
            meta_path: dst_home.join(".local/share/thrdr/meta.json"),
            settings: Settings::default(),
            settings_path: dst_home.join(".config/thrdr/config.json"),
        });

        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        );
        assert_eq!(dst_app.focus, Focus::SelectMode);
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
        );
        assert_eq!(dst_app.focus, Focus::ImportModal);
        assert_eq!(dst_app.import_mode, ImportMode::Native);

        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        );
        assert_eq!(dst_app.import_mode, ImportMode::ArchiveOnly);

        for c in out_zip.to_string_lossy().chars() {
            handle_key(
                &mut dst_app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );

        assert_eq!(dst_app.focus, Focus::Sessions);
        assert_eq!(dst_app.sessions.len(), 2);
        assert!(dst_app.sessions.iter().all(|s| s.is_imported()));
        assert!(
            dst_app
                .status_msg
                .as_ref()
                .is_some_and(|(m, err)| !*err && m.contains("Imported 2 sessions"))
        );

        // Verify SelectMode navigation (j/k/Ctrl+j/Ctrl+k) and Ctrl+E exit clears selection.
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        );
        assert_eq!(dst_app.focus, Focus::SelectMode);
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
        );
        assert_eq!(dst_app.selected, 1);
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        );
        assert_eq!(dst_app.selected, 0);
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        );
        assert_eq!(dst_app.marked.len(), 1);

        // Render check across SelectMode, ExportModal, ImportModal, and Sessions (imported badge).
        let backend = ratatui::backend::TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut dst_app)).unwrap();
        let buf_text = buffer_text(terminal.backend().buffer());
        assert!(buf_text.contains("Sessions · 1 selected"));
        assert!(buf_text.contains("imported ·"));

        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        terminal.draw(|f| render(f, &mut dst_app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("Export"));

        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        );
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
        );
        terminal.draw(|f| render(f, &mut dst_app)).unwrap();
        let import_text = buffer_text(terminal.backend().buffer());
        assert!(import_text.contains("native (agy → handoff)"));
        assert!(import_text.contains("archive only"));

        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        );
        handle_key(
            &mut dst_app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        );
        assert_eq!(dst_app.focus, Focus::Sessions);
        assert!(dst_app.marked.is_empty());

        terminal.draw(|f| render(f, &mut dst_app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("? keys"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn import_file_chooser_lists_navigates_and_filters() {
        let home = std::env::temp_dir().join(format!("thrdr-tui-picker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("sub")).unwrap();
        std::fs::create_dir_all(home.join(".hidden")).unwrap();
        std::fs::write(home.join("a.zip"), b"x").unwrap();
        std::fs::write(home.join("B.ZIP"), b"x").unwrap();
        std::fs::write(home.join("notes.txt"), b"x").unwrap();
        std::fs::write(home.join("sub/inner.zip"), b"x").unwrap();

        let mut app = App::new(RunOptions {
            sessions: Vec::new(),
            home: home.clone(),
            initial_query: String::new(),
            initial_tool: None,
            initial_tag: None,
            initial_group: None,
            initial_starred: false,
            meta: MetaStore::default(),
            meta_path: home.join(".local/share/thrdr/meta.json"),
            settings: Settings::default(),
            settings_path: home.join(".config/thrdr/config.json"),
        });
        let names = |app: &App| -> Vec<String> {
            app.import_entries.iter().map(|e| e.name.clone()).collect()
        };
        let press = |app: &mut App, code: KeyCode| {
            handle_key(app, KeyEvent::new(code, KeyModifiers::NONE));
        };

        // Opens in home: `..`, archives, then folders; hidden entries and non-zips are left out.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        );
        press(&mut app, KeyCode::Char('i'));
        assert_eq!(app.focus, Focus::ImportModal);
        assert_eq!(app.import_input.as_str(), "~/");
        let listed = names(&app);
        assert_eq!(listed[0], "..");
        assert_eq!(listed.len(), 4);
        assert!(listed[1..3].contains(&"a.zip".to_string()));
        assert!(listed[1..3].contains(&"B.ZIP".to_string()));
        assert_eq!(listed[3], "sub");
        assert_eq!(app.import_selected, 1);

        // Arrows move and clamp.
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.import_selected, 3);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.import_selected, 2);

        // Typing filters; Enter on a folder opens it and preselects its archive.
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(names(&app), vec!["sub".to_string()]);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.import_input.as_str(), "~/sub/");
        assert_eq!(names(&app), vec!["..".to_string(), "inner.zip".to_string()]);
        assert_eq!(app.import_selected, 1);

        // Backspace after `/` goes up a folder; `..` from home leaves the `~/` form.
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.import_input.as_str(), "~/");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.import_selected, 0);
        press(&mut app, KeyCode::Enter);
        let parent = home.parent().unwrap();
        assert_eq!(app.import_input.as_str(), format!("{}/", parent.display()));

        // `~` or `/` right after a `/` restarts the path.
        press(&mut app, KeyCode::Char('~'));
        assert_eq!(app.import_input.as_str(), "~");
        press(&mut app, KeyCode::Char('/'));
        assert_eq!(app.import_input.as_str(), "~/");
        press(&mut app, KeyCode::Char('/'));
        assert_eq!(app.import_input.as_str(), "/");

        // A dot filter reveals hidden folders; no match shows an empty list.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        press(&mut app, KeyCode::Char('.'));
        assert!(names(&app).contains(&".hidden".to_string()));
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Char('q'));
        assert!(app.import_entries.is_empty());
        press(&mut app, KeyCode::Enter);
        assert!(app.import_error.is_some());
        assert_eq!(app.focus, Focus::ImportModal);

        // Renders the list.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        let backend = ratatui::backend::TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("a.zip"));
        assert!(text.contains("sub/"));
        assert!(text.contains("archive only"));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn split_picker_input_resolves_folder_and_filter() {
        let home = Path::new("/home/u");
        assert_eq!(
            split_picker_input("", home),
            (PathBuf::from("/home/u"), String::new())
        );
        assert_eq!(
            split_picker_input("~", home),
            (PathBuf::from("/home/u"), String::new())
        );
        assert_eq!(
            split_picker_input("~/a/../b/x.z", home),
            (PathBuf::from("/home/u/b"), "x.z".to_string())
        );
        assert_eq!(
            split_picker_input("'/tmp/out.zip'", home),
            (PathBuf::from("/tmp"), "out.zip".to_string())
        );
        assert_eq!(
            split_picker_input("docs/", home),
            (PathBuf::from("/home/u/docs"), String::new())
        );
        assert_eq!(picker_dir_input(Path::new("/home/u"), home), "~/");
        assert_eq!(picker_dir_input(Path::new("/home/u/d"), home), "~/d/");
        assert_eq!(picker_dir_input(Path::new("/"), home), "/");
    }

    #[test]
    fn open_with_modal_triggers_selection_and_renders_cleanly() {
        let mut app = sample_app("Cross harness", "open_with");
        // Override available tools deterministically (exclude Agy to verify unavailable tools are omitted).
        app.available_tools = vec![Tool::Claude, Tool::Codex, Tool::Omp];

        // Trigger via Shift+Enter, Alt+Enter (\x1b\r Shift+Enter binding), and Ctrl+Enter
        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)).is_none());
        assert_eq!(app.focus, Focus::OpenWithModal);
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)
            )
            .is_none()
        );
        assert_eq!(app.focus, Focus::OpenWithModal);
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);

        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)).is_none());
        assert_eq!(app.focus, Focus::OpenWithModal);
        assert_eq!(
            app.open_with_tools,
            vec![Tool::Claude, Tool::Codex, Tool::Omp]
        );
        assert_eq!(app.open_with_selected, 0);

        // Global shortcuts like Tab must not trigger while modal is open
        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)).is_none());
        assert_eq!(app.filters.tool, None);
        assert_eq!(app.focus, Focus::OpenWithModal);

        // Render modal via TestBackend
        let backend = ratatui::backend::TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("Open with"));
        assert!(text.contains("claude"));
        assert!(text.contains("resume"));
        assert!(text.contains("codex"));
        assert!(text.contains("omp"));
        assert!(text.contains("handoff"));
        assert!(!text.contains("● agy"));
        assert!(text.contains("↑↓ select  ⏎ open  Esc cancel"));

        // Pressing Enter on default selection (index 0 == original tool) returns Resume, NOT Handoff
        match handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            Some(Some(LaunchAction::Resume(s))) => {
                assert_eq!(s.id, "1");
                assert_eq!(s.tool, Tool::Claude);
            }
            other => panic!("expected Resume, got {other:?}"),
        }

        // Esc closes modal cleanly
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);

        // Sessions footer shows core shortcuts
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let footer = buffer_text(terminal.backend().buffer());
        assert!(footer.contains("⇧⏎ open"));
        assert!(footer.contains("? keys"));

        // Trigger via Ctrl+X, navigate down, and press Enter for Handoff
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)
            )
            .is_none()
        );
        assert_eq!(app.focus, Focus::OpenWithModal);
        assert_eq!(app.open_with_selected, 0);

        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.open_with_selected, 1);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.open_with_selected, 2);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
        );
        assert_eq!(app.open_with_selected, 1);

        match handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            Some(Some(LaunchAction::Handoff { session, target })) => {
                assert_eq!(session.id, "1");
                assert_eq!(session.tool, Tool::Claude);
                assert_eq!(target, Tool::Codex);
            }
            other => panic!("expected Handoff to Codex, got {other:?}"),
        }

        // Ctrl+X and q close back to Sessions
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::Sessions);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::OpenWithModal);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        );
        assert_eq!(app.focus, Focus::Sessions);

        // Original tool still appears first even if not in available_tools; imported non-omp shows handoff
        let imported_agy = Session::new(
            "agy-9".to_string(),
            Tool::Agy,
            "Imported Agy".to_string(),
            None,
            None,
            PathBuf::from("/tmp/agy.jsonl"),
            Vec::new(),
        )
        .with_imported_transcript(Some(PathBuf::from("/tmp/transcript.md")));
        app.sessions = vec![imported_agy];
        app.available_tools = vec![Tool::Claude];
        app.refresh_hits();
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.open_with_tools, vec![Tool::Agy, Tool::Claude]);
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let imp_text = buffer_text(terminal.backend().buffer());
        assert!(imp_text.contains("● agy"));
        assert!(imp_text.contains("● claude"));
        assert!(imp_text.contains("handoff"));
        // Imported agy should not display "resume" inside the modal rows
        let modal_lines: Vec<&str> = imp_text.lines().filter(|l| l.contains("● agy")).collect();
        assert_eq!(modal_lines.len(), 1);
        assert!(modal_lines[0].contains("handoff"));
        assert!(!modal_lines[0].contains("resume"));
    }

    #[test]
    fn star_pin_setting_and_filter_flow() {
        let now = chrono::Utc::now();
        let older = Session::new(
            "old-1".to_string(),
            Tool::Claude,
            "Older chat".to_string(),
            Some("/tmp/proj".to_string()),
            Some(now - chrono::Duration::days(5)),
            PathBuf::from("/tmp/old.jsonl"),
            vec![PreviewMessage {
                is_user: true,
                text: "older".to_string(),
            }],
        );
        let newer = Session::new(
            "new-2".to_string(),
            Tool::Codex,
            "Newer chat".to_string(),
            Some("/tmp/proj".to_string()),
            Some(now),
            PathBuf::from("/tmp/new.jsonl"),
            vec![PreviewMessage {
                is_user: true,
                text: "newer".to_string(),
            }],
        );

        let meta_path =
            std::env::temp_dir().join(format!("thrdr-test-star-meta-{}.json", std::process::id()));
        let settings_path =
            std::env::temp_dir().join(format!("thrdr-test-star-cfg-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&meta_path);
        let _ = std::fs::remove_file(&settings_path);

        let mut app = App::new(RunOptions {
            sessions: vec![older, newer],
            home: PathBuf::from("/tmp"),
            initial_query: String::new(),
            initial_tool: None,
            initial_tag: None,
            initial_group: None,
            initial_starred: false,
            meta: MetaStore::default(),
            meta_path: meta_path.clone(),
            settings: Settings::default(),
            settings_path: settings_path.clone(),
        });

        // Initially newest session is first.
        assert_eq!(app.sessions[app.hits[0].index].id, "new-2");
        assert_eq!(app.sessions[app.hits[1].index].id, "old-1");

        // Move down to older session and star it via Ctrl+S -> pinned to top and stays selected.
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            app.sessions[app.selected_session_idx().unwrap()].id,
            "old-1"
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        );
        assert!(app.sessions[app.hits[0].index].starred);
        assert_eq!(app.sessions[app.hits[0].index].id, "old-1");
        assert_eq!(app.selected, 0);

        // Render shows ★ badge and core footer hints without inactive filter chip noise.
        let backend = ratatui::backend::TestBackend::new(115, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("★ Older chat"));
        assert!(!text.contains("★:all"));
        assert!(!text.contains("tool:all"));
        assert!(text.contains("^S star"));
        assert!(text.contains("? keys"));

        // Alt+s filters down to starred sessions only and lights up the ★ starred chip.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT),
        );
        assert!(app.filters.starred_only);
        assert_eq!(app.hits.len(), 1);
        assert_eq!(app.sessions[app.hits[0].index].id, "old-1");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("★ starred"));

        // Esc clears active starred filter back to all sessions.
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.filters.starred_only);
        assert_eq!(app.hits.len(), 2);

        // Open Settings (Ctrl+O), jump to Pin starred sessions (index 4), toggle off -> chronological order.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::SettingsModal);
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("Pin starred sessions"));

        for _ in 0..4 {
            handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.settings.pin_starred);
        assert_eq!(app.sessions[app.hits[0].index].id, "new-2");
        assert_eq!(app.sessions[app.hits[1].index].id, "old-1");
        // Selection followed the starred session down to index 1.
        assert_eq!(app.selected, 1);

        // Metadata persisted star state on disk.
        let reloaded_meta = MetaStore::load(&meta_path);
        assert!(reloaded_meta.sessions["claude:old-1"].starred);

        let _ = std::fs::remove_file(&meta_path);
        let _ = std::fs::remove_file(&settings_path);
    }

    #[test]
    fn groups_modal_and_workspace_tabs_flow() {
        let now = chrono::Utc::now();
        let s1 = Session::new(
            "g-1".to_string(),
            Tool::Claude,
            "Quarterly taxes".to_string(),
            Some("/tmp/biz".to_string()),
            Some(now),
            PathBuf::from("/tmp/g1.jsonl"),
            vec![PreviewMessage {
                is_user: true,
                text: "invoice planning".to_string(),
            }],
        );
        let s2 = Session::new(
            "g-2".to_string(),
            Tool::Codex,
            "YouTube outline".to_string(),
            Some("/tmp/nn".to_string()),
            Some(now - chrono::Duration::hours(1)),
            PathBuf::from("/tmp/g2.jsonl"),
            vec![PreviewMessage {
                is_user: true,
                text: "local ai script".to_string(),
            }],
        );

        let meta_path =
            std::env::temp_dir().join(format!("thrdr-test-grp-meta-{}.json", std::process::id()));
        let settings_path =
            std::env::temp_dir().join(format!("thrdr-test-grp-cfg-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&meta_path);
        let _ = std::fs::remove_file(&settings_path);

        let mut app = App::new(RunOptions {
            sessions: vec![s1, s2],
            home: PathBuf::from("/tmp"),
            initial_query: String::new(),
            initial_tool: None,
            initial_tag: None,
            initial_group: None,
            initial_starred: false,
            meta: MetaStore::default(),
            meta_path: meta_path.clone(),
            settings: Settings::default(),
            settings_path: settings_path.clone(),
        });

        assert!(!app.has_group_tabs());

        // Open Groups modal with Alt+g, create "business", and assign to first session.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT),
        );
        assert_eq!(app.focus, Focus::GroupModal);
        for c in "business".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);
        assert_eq!(app.sessions[0].group.as_deref(), Some("business"));
        assert!(app.has_group_tabs());

        // Move to second session and create "neuralnine".
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT),
        );
        for c in "neuralnine".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[1].group.as_deref(), Some("neuralnine"));

        // Switch to "business" tab via Alt+Right (or Alt+2) -> only g-1 visible, folders scoped.
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.filters.group.as_deref(), Some("business"));
        assert_eq!(app.hits.len(), 1);
        assert_eq!(app.sessions[app.hits[0].index].id, "g-1");
        assert_eq!(app.folders.len(), 2); // All folders + /tmp/biz only

        // Search works cleanly inside the active group tab.
        for c in "invoice".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        assert_eq!(app.hits.len(), 1);
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.query.is_empty());

        // Alt+3 jumps directly to "neuralnine" tab.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT),
        );
        assert_eq!(app.filters.group.as_deref(), Some("neuralnine"));
        assert_eq!(app.hits.len(), 1);
        assert_eq!(app.sessions[app.hits[0].index].id, "g-2");

        // Render tab strip cleanly.
        let backend = ratatui::backend::TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("All 2"));
        assert!(rendered.contains("business 1"));
        assert!(rendered.contains("neuralnine 1"));

        // Alt+1 returns to All tab, then delete "business" group via Ctrl+D in GroupModal.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT),
        );
        assert!(app.filters.group.is_none());
        assert_eq!(app.hits.len(), 2);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.meta.all_group_names(), vec!["neuralnine"]);
        assert!(app.sessions[0].group.is_none());

        let _ = std::fs::remove_file(&meta_path);
        let _ = std::fs::remove_file(&settings_path);
    }

    #[test]
    fn active_only_chips_and_help_modal() {
        let mut app = sample_app("Help test", "help_modal");
        let backend = ratatui::backend::TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();

        // With no active filters, no *:all chips clutter the search bar.
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let clean = buffer_text(terminal.backend().buffer());
        assert!(!clean.contains("tool:all"));
        assert!(!clean.contains("time:all"));
        assert!(!clean.contains("dir:all"));

        // Activating a tool filter renders only that active chip.
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let filtered = buffer_text(terminal.backend().buffer());
        assert!(filtered.contains(" claude "));
        assert!(!filtered.contains("time:all"));
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // '?' on empty search opens HelpModal; '?' with non-empty query types normally.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
        );
        assert_eq!(app.focus, Focus::HelpModal);
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let help = buffer_text(terminal.backend().buffer());
        assert!(help.contains("Keybindings"));
        assert!(help.contains("Groups (create, assign, delete)"));
        assert!(help.contains("Select mode (export / import)"));

        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);

        // Typing into search bar still lets '?' be typed as part of a query; F1 still opens help.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
        );
        assert_eq!(app.focus, Focus::Sessions);
        assert_eq!(app.query.as_str(), "a?");

        handle_key(&mut app, KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::HelpModal);
    }

    #[test]
    fn custom_keybindings_editor_rebind_conflict_and_persist() {
        let mut app = sample_app("Keybind test", "keybinds_ui");
        let _ = std::fs::remove_file(&app.settings_path);
        let _ = std::fs::remove_file(&app.meta_path);

        // Open Settings -> move to Keybindings (index 5) -> Enter opens KeybindsModal.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::SettingsModal);
        for _ in 0..5 {
            handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::KeybindsModal);
        assert_eq!(KeyAction::ALL[app.keybinds_selected], KeyAction::Star);

        // Trying to bind a conflicting key (Ctrl+G, used by Tags) reports an error and leaves Star unchanged.
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.keybinds_capturing);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        );
        assert!(!app.keybinds_capturing);
        assert!(
            app.keybinds_error
                .as_deref()
                .is_some_and(|e| e.contains("Already bound"))
        );
        assert_eq!(
            app.settings.keybinds.get(KeyAction::Star),
            KeyAction::Star.default_key()
        );

        // Rebind Star to Alt+b -> persists to config.json and renders in footer + help.
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
        );
        assert!(!app.keybinds_capturing);
        assert!(app.keybinds_error.is_none());
        assert_eq!(app.settings.keybinds.label(KeyAction::Star), "Alt+b");

        let reloaded = Settings::load(&app.settings_path);
        assert_eq!(reloaded.keybinds.label(KeyAction::Star), "Alt+b");

        // Render keybinds modal cleanly, then Esc -> Settings ("1 custom →") -> Esc -> Sessions.
        let backend = ratatui::backend::TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("Alt+b"));

        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::SettingsModal);
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("1 custom →"));

        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Sessions);
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("Alt+b star"));

        // Old Ctrl+S no longer stars; new Alt+b stars!
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        );
        assert!(!app.sessions[0].starred);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
        );
        assert!(app.sessions[0].starred);

        // Help modal reflects remapped binding dynamically.
        handle_key(&mut app, KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("Alt+b"));
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Reset all via Ctrl+W in KeybindsModal restores Ctrl+S.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::KeybindsModal);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert!(app.settings.keybinds.is_default());

        let _ = std::fs::remove_file(&app.settings_path);
        let _ = std::fs::remove_file(&app.meta_path);
    }

    #[test]
    fn search_and_modals_support_arrow_cursor_and_ctrl_word_delete() {
        let mut app = sample_app("Rust CLI build", "text_edit");

        // Main search bar: Left/Right/Home/End insert in middle, Ctrl+Backspace/Ctrl+Delete delete words.
        for c in "rust build".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        assert_eq!(app.query.as_str(), "rust build");
        for _ in 0..5 {
            handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        for c in "cli ".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        assert_eq!(app.query.as_str(), "rust cli build");

        // Ctrl+Delete deletes forward word ("build"); Ctrl+Backspace deletes backward word ("cli").
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
        );
        assert_eq!(app.query.as_str(), "rust cli ");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(app.query.as_str(), "rust ");

        // Ctrl+Left jumps to start of word, Home/End work.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
        );
        assert_eq!(app.query.as_str(), "!rust ");
        handle_key(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        handle_key(&mut app, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(app.query.as_str(), "rust ");

        // Preview search (Ctrl+/) also supports Left/Right and Ctrl+Backspace / Ctrl+Delete.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.focus, Focus::PreviewSearch);
        for c in "foo bar".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        for _ in 0..4 {
            handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        );
        assert_eq!(app.preview_query.as_str(), "foox bar");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(app.preview_query.as_str(), " bar");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
        );
        assert_eq!(app.preview_query.as_str(), "");
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Group modal supports Left/Right and Ctrl+Backspace / Ctrl+Delete.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT),
        );
        assert_eq!(app.focus, Focus::GroupModal);
        for c in "work notes".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
        );
        assert_eq!(app.group_input.as_str(), "work ");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(app.group_input.as_str(), "");
    }

    fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }
}
