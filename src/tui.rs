use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, List, ListItem, ListState, Padding, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState,
};
use ratatui::{Frame, Terminal};

use crate::model::{PreviewMessage, Session, Tool, shorten_path};
use crate::resume;
use crate::search::{self, Filters, MatchLoc, SearchHit};

// Muted, terminal-theme-friendly palette (works well across dark themes).
const COL_BORDER: Color = Color::Indexed(239);
const COL_BORDER_FOCUS: Color = Color::Indexed(75);
const COL_DIM: Color = Color::Indexed(243);
const COL_MUTED: Color = Color::Indexed(248);
const COL_SEL_BG: Color = Color::Indexed(236);
const COL_CODE_BG: Color = Color::Indexed(234);
const COL_CODE_FG: Color = Color::Indexed(189);
const COL_HEADING: Color = Color::Indexed(117);
const COL_QUOTE: Color = Color::Indexed(246);
const COL_ACCENT: Color = Color::Indexed(75);
const COL_MATCH_BG: Color = Color::Indexed(160);
const COL_USER: Color = Color::Indexed(81);
const COL_ASSISTANT: Color = Color::Indexed(114);
const COL_BAR_BG: Color = Color::Indexed(235);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Sessions,
    Folders,
    PreviewSearch,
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
    /// preferring the wrapped sub-row containing the full phrase, then longest term, then any term.
    fn find_row_for_loc(
        &self,
        target_loc: MatchLoc,
        phrase_lc: &str,
        terms: &[String],
    ) -> Option<usize> {
        let primary = terms
            .iter()
            .max_by_key(|t| t.len())
            .map(String::as_str)
            .unwrap_or(phrase_lc);

        let mut first_row = None;
        let mut primary_row = None;
        let mut any_row = None;

        for (row_idx, row) in self.rows.iter().enumerate() {
            if row.loc != Some(target_loc) {
                if first_row.is_some() {
                    break;
                }
                continue;
            }
            first_row.get_or_insert(row_idx);
            let lc = row.text.to_lowercase();
            if terms.len() > 1 && lc.contains(phrase_lc) {
                return Some(row_idx);
            }
            if primary_row.is_none() && lc.contains(primary) {
                primary_row = Some(row_idx);
            }
            if any_row.is_none() && terms.iter().any(|t| lc.contains(t.as_str())) {
                any_row = Some(row_idx);
            }
        }
        primary_row.or(any_row).or(first_row)
    }

    /// Collect every visual row matching an in-session search query.
    fn find_all_rows(&self, phrase_lc: &str, terms: &[String]) -> Vec<usize> {
        if terms.is_empty() {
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
            if terms.len() > 1 {
                if lc.contains(phrase_lc) {
                    exact.push(row_idx);
                } else if terms.iter().any(|t| lc.contains(t.as_str())) {
                    fallback.push(row_idx);
                }
            } else if lc.contains(terms[0].as_str()) {
                exact.push(row_idx);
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

struct App {
    sessions: Vec<Session>,
    home: PathBuf,
    query: String,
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
    preview_query: String,
    preview_matches: Vec<usize>,
    preview_match_idx: usize,
}

impl App {
    fn new(sessions: Vec<Session>, home: PathBuf, initial_query: String, tool: Option<Tool>) -> Self {
        let folders = build_folder_list(&sessions);
        let filters = Filters {
            tool,
            ..Filters::default()
        };

        let mut app = Self {
            sessions,
            home,
            query: initial_query,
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
            preview_query: String::new(),
            preview_matches: Vec::new(),
            preview_match_idx: 0,
        };
        app.refresh_hits();
        app
    }

    fn query_phrase(&self) -> String {
        self.query.trim().to_lowercase()
    }

    fn query_terms(&self) -> Vec<String> {
        self.query_phrase()
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect()
    }

    fn preview_phrase(&self) -> String {
        self.preview_query.trim().to_lowercase()
    }

    fn preview_terms(&self) -> Vec<String> {
        self.preview_phrase()
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect()
    }

    fn refresh_hits(&mut self) {
        self.hits = search::search(&self.sessions, &self.query, &self.filters);
        self.selected = 0;
        self.list_scroll = 0;
        self.preview_query.clear();
        self.preview_matches.clear();
        self.preview_match_idx = 0;
        self.needs_scroll_to_match = true;
    }

    fn refresh_preview_matches(&mut self) {
        let phrase = self.preview_phrase();
        let terms = self.preview_terms();
        self.preview_matches = self
            .wrapped_preview
            .as_ref()
            .map(|w| w.find_all_rows(&phrase, &terms))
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
            let phrase = self.query_phrase();
            let terms = self.query_terms();
            if terms.is_empty() {
                self.preview_scroll = 0;
                return;
            }

            let target_loc = self.selected_hit().and_then(|h| h.match_loc).or_else(|| {
                search::find_best_message_line(&self.sessions[session_idx].messages, &phrase, &terms)
                    .map(|(loc, _)| loc)
            });

            let row = target_loc.and_then(|loc| {
                self.wrapped_preview
                    .as_ref()
                    .and_then(|w| w.find_row_for_loc(loc, &phrase, &terms))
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

fn build_folder_list(sessions: &[Session]) -> Vec<(Option<String>, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for s in sessions {
        if let Some(cwd) = &s.cwd {
            *counts.entry(cwd.clone()).or_insert(0) += 1;
        }
    }
    let mut items: Vec<(Option<String>, usize)> = counts
        .into_iter()
        .map(|(k, v)| (Some(k), v))
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    items.insert(0, (None, sessions.len()));
    items
}

/// Launch the interactive TUI. Returns `Some(session)` if the user pressed Enter to resume.
pub fn run(
    sessions: Vec<Session>,
    home: PathBuf,
    initial_query: String,
    tool: Option<Tool>,
) -> io::Result<Option<Session>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(sessions, home, initial_query, tool);
    let result = event_loop(&mut terminal, &mut app);

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<Option<Session>> {
    loop {
        terminal.draw(|frame| render(frame, app))?;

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

/// Returns `Some(None)` to quit, `Some(Some(session))` to resume, or `None` to keep running.
fn handle_key(app: &mut App, key: KeyEvent) -> Option<Option<Session>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    if ctrl && key.code == KeyCode::Char('c') {
        return Some(None);
    }

    // In Unix terminals, Ctrl+/ sends ASCII 0x1F, which crossterm decodes as Ctrl+'7'
    // (modern protocols send Ctrl+'/', Windows/others send Ctrl+'_').
    if ctrl && matches!(key.code, KeyCode::Char('/' | '_' | '7')) {
        if app.focus == Focus::PreviewSearch {
            app.focus = Focus::Sessions;
        } else if app.selected_session_idx().is_some() {
            app.focus = Focus::PreviewSearch;
        }
        return None;
    }

    match key.code {
        KeyCode::Tab => {
            app.filters.tool = Tool::next_filter(app.filters.tool);
            app.refresh_hits();
            return None;
        }
        KeyCode::Char('t') if ctrl => {
            app.filters.time_range = app.filters.time_range.next();
            app.refresh_hits();
            return None;
        }
        KeyCode::Char('f') if ctrl => {
            if app.show_folders && app.focus == Focus::Folders {
                app.show_folders = false;
                app.focus = Focus::Sessions;
            } else {
                app.show_folders = true;
                app.focus = Focus::Folders;
            }
            return None;
        }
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
        _ => {}
    }

    match app.focus {
        Focus::PreviewSearch => match key.code {
            KeyCode::Esc => {
                app.preview_query.clear();
                app.preview_matches.clear();
                app.preview_match_idx = 0;
                app.focus = Focus::Sessions;
                app.needs_scroll_to_match = true;
            }
            KeyCode::Enter if shift => app.step_preview_match(-1),
            KeyCode::Enter | KeyCode::Down => app.step_preview_match(1),
            KeyCode::Up => app.step_preview_match(-1),
            KeyCode::Char('n' | 'j') if ctrl => app.step_preview_match(1),
            KeyCode::Char('p' | 'k') if ctrl => app.step_preview_match(-1),
            KeyCode::Char('w') if ctrl => {
                app.preview_query.clear();
                app.refresh_preview_matches();
            }
            KeyCode::Backspace => {
                if app.preview_query.pop().is_some() {
                    app.refresh_preview_matches();
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                app.preview_query.push(c);
                app.refresh_preview_matches();
            }
            _ => {}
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
            KeyCode::Char('w') if ctrl => {
                app.query.clear();
                app.refresh_hits();
            }
            KeyCode::Enter => {
                if let Some(idx) = app.selected_session_idx() {
                    return Some(Some(app.sessions[idx].clone()));
                }
            }
            KeyCode::Esc => {
                if !app.query.is_empty() {
                    app.query.clear();
                    app.refresh_hits();
                } else if app.filters.is_active() {
                    app.filters.clear();
                    app.folder_state.select(Some(0));
                    app.refresh_hits();
                } else {
                    return Some(None);
                }
            }
            KeyCode::Backspace => {
                if app.query.pop().is_some() {
                    app.refresh_hits();
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                app.query.push(c);
                app.refresh_hits();
            }
            _ => {}
        },
    }

    None
}

fn render(frame: &mut Frame, app: &mut App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_search_bar(frame, app, outer[0]);

    if app.show_folders {
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(22),
                Constraint::Percentage(36),
                Constraint::Percentage(42),
            ])
            .split(outer[1]);
        render_folders(frame, app, panes[0]);
        render_sessions(frame, app, panes[1]);
        render_preview(frame, app, panes[2]);
    } else {
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
            .split(outer[1]);
        render_sessions(frame, app, panes[0]);
        render_preview(frame, app, panes[1]);
    }

    render_footer(frame, app, outer[2]);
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
            Style::default()
                .fg(COL_ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{}/{} ", app.hits.len(), app.sessions.len()),
            Style::default().fg(COL_DIM),
        ),
    ]);

    let block = pane_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Build filter chips on the right side of the search bar.
    let tool_chip = match app.filters.tool {
        Some(t) => Span::styled(
            format!(" {t} "),
            Style::default()
                .fg(Color::Black)
                .bg(tool_color(t))
                .add_modifier(Modifier::BOLD),
        ),
        None => Span::styled(" tool:all ", Style::default().fg(COL_DIM).bg(COL_BAR_BG)),
    };

    let time_chip = if app.filters.time_range != search::TimeRange::All {
        Span::styled(
            format!(" {} ", app.filters.time_range.label()),
            Style::default()
                .fg(Color::Black)
                .bg(COL_ACCENT)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" time:all ", Style::default().fg(COL_DIM).bg(COL_BAR_BG))
    };

    let dir_chip = match &app.filters.cwd {
        Some(c) => {
            let short = shorten_path(c, Some(&app.home));
            let compact = truncate_chars(&short, 20);
            Span::styled(
                format!(" {compact} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(COL_ACCENT)
                    .add_modifier(Modifier::BOLD),
            )
        }
        None => Span::styled(" dir:all ", Style::default().fg(COL_DIM).bg(COL_BAR_BG)),
    };

    let chips_len = tool_chip.content.chars().count()
        + time_chip.content.chars().count()
        + dir_chip.content.chars().count()
        + 2;

    let mut left_spans = vec![Span::styled(
        "❯ ",
        Style::default()
            .fg(if focused { COL_ACCENT } else { COL_DIM })
            .add_modifier(Modifier::BOLD),
    )];
    let mut left_len = 2;

    if app.query.is_empty() && focused {
        left_spans.push(Span::styled("▏", Style::default().fg(COL_ACCENT)));
        left_spans.push(Span::styled(
            "search titles, folders, chats…",
            Style::default().fg(COL_DIM),
        ));
        left_len += 31;
    } else {
        left_spans.push(Span::raw(&app.query));
        left_len += app.query.chars().count();
        if focused {
            left_spans.push(Span::styled("▏", Style::default().fg(COL_ACCENT)));
            left_len += 1;
        }
    }

    let inner_w = inner.width as usize;
    let gap = inner_w.saturating_sub(left_len + chips_len);
    if gap >= 2 {
        left_spans.push(Span::raw(" ".repeat(gap)));
        left_spans.push(tool_chip);
        left_spans.push(Span::raw(" "));
        left_spans.push(time_chip);
        left_spans.push(Span::raw(" "));
        left_spans.push(dir_chip);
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
    let block = pane_block(" Sessions ", app.focus == Focus::Sessions);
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

    let phrase = app.query_phrase();
    let terms = app.query_terms();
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
        let dim = apply_bg(Style::default().fg(if is_sel { COL_MUTED } else { COL_DIM }), bg);
        let dot = apply_bg(Style::default().fg(t_col), bg);
        let marker = if is_sel {
            Span::styled("▎", Style::default().fg(COL_ACCENT).bg(COL_SEL_BG))
        } else {
            Span::raw(" ")
        };

        // Line 1: marker + tool dot + truncated title + right-aligned relative date
        let rel_date = s.relative_date();
        let date_w = display_width(&rel_date);
        let prefix_w = 4; // "▎ ● "
        let title_budget = inner_w.saturating_sub(prefix_w + date_w + 2);
        let title_text = truncate_width(&s.title, title_budget);
        let title_w = display_width(&title_text);
        let right_pad = inner_w.saturating_sub(prefix_w + title_w + date_w);

        let mut line1 = vec![
            marker.clone(),
            Span::styled(" ● ", dot),
        ];
        line1.extend(highlight_spans(&title_text, &phrase, &terms, base, true));
        if right_pad > 0 {
            line1.push(Span::styled(" ".repeat(right_pad), dim));
        }
        line1.push(Span::styled(rel_date, dim));

        // Line 2: marker + indent + tool name + separator + snippet or compact project folder
        let tool_name = s.tool.to_string();
        let sub_prefix_w = 4 + display_width(&tool_name) + 3; // "▎   claude · "
        let sub_budget = inner_w.saturating_sub(sub_prefix_w);

        let mut line2 = vec![
            marker,
            Span::styled("   ", dim),
            Span::styled(tool_name, dot),
            Span::styled(" · ", dim),
        ];

        let used_sub_w = if let Some(snippet) = &hit.snippet {
            let trimmed_snip = truncate_width(snippet, sub_budget.saturating_sub(2));
            let w = display_width(&trimmed_snip) + 2;
            line2.push(Span::styled("↳ ", dim));
            line2.extend(highlight_spans(&trimmed_snip, &phrase, &terms, dim, false));
            w
        } else {
            let compact = truncate_width(&s.compact_cwd(Some(&app.home)), sub_budget);
            let w = display_width(&compact);
            line2.extend(highlight_spans(&compact, &phrase, &terms, dim, true));
            w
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

    let show_in_session_bar =
        app.focus == Focus::PreviewSearch || !app.preview_query.is_empty();
    let use_preview_query = !app.preview_query.is_empty();
    let (phrase, terms) = if use_preview_query {
        (app.preview_phrase(), app.preview_terms())
    } else {
        (app.query_phrase(), app.query_terms())
    };
    let dim = Style::default().fg(COL_DIM);
    let bold = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);

    let (header_area, search_bar_area, body_area) = if show_in_session_bar {
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        (sections[0], Some(sections[1]), sections[2])
    } else {
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(4), Constraint::Min(1)])
            .split(inner);
        (sections[0], None, sections[1])
    };

    let s = &app.sessions[idx];
    let inner_w = inner.width as usize;

    // Header Line 1: Bold title + right-aligned colored tool pill
    let tool_pill_text = format!(" {} ", s.tool);
    let pill_w = display_width(&tool_pill_text);
    let title_budget = inner_w.saturating_sub(pill_w + 2);
    let title_disp = truncate_width(&s.title, title_budget);
    let title_gap = inner_w.saturating_sub(display_width(&title_disp) + pill_w);
    let mut header_line1 = highlight_spans(&title_disp, &phrase, &terms, bold, !use_preview_query);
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

    // Header Line 2: Dir + date
    let date_str = s.display_date();
    let cwd_budget = inner_w.saturating_sub(date_str.chars().count() + 8);
    let cwd_display = truncate_chars(&s.short_cwd(Some(&app.home)), cwd_budget);
    let mut header_line2 = vec![Span::styled("dir ", dim)];
    header_line2.extend(highlight_spans(
        &cwd_display,
        &phrase,
        &terms,
        Style::default().fg(COL_MUTED),
        !use_preview_query,
    ));
    header_line2.push(Span::styled("  ·  ", dim));
    header_line2.push(Span::styled(date_str, dim));

    // Header Line 3: Resume command
    let cmd_preview = truncate_chars(&resume::command_preview(s), inner_w.saturating_sub(4));
    let header_line3 = vec![
        Span::styled("cmd ", dim),
        Span::styled(cmd_preview, Style::default().fg(tool_color(s.tool))),
    ];

    let header = Paragraph::new(vec![
        Line::from(header_line1),
        Line::from(header_line2),
        Line::from(header_line3),
        Line::from(Span::styled("─".repeat(inner_w), Style::default().fg(COL_BORDER))),
    ]);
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
            format!(" {}/{} ", app.preview_match_idx + 1, app.preview_matches.len())
        };
        let mut bar_spans = vec![
            Span::styled(
                " / ",
                Style::default()
                    .fg(COL_ACCENT)
                    .bg(COL_BAR_BG)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(&app.preview_query, Style::default().bg(COL_BAR_BG)),
        ];
        let mut used = 3 + app.preview_query.chars().count();
        if app.focus == Focus::PreviewSearch {
            bar_spans.push(Span::styled(
                "▏",
                Style::default().fg(COL_ACCENT).bg(COL_BAR_BG),
            ));
            used += 1;
        }
        let count_w = count_text.chars().count();
        let pad = (bar_area.width as usize).saturating_sub(used + count_w);
        if pad > 0 {
            bar_spans.push(Span::styled(" ".repeat(pad), Style::default().bg(COL_BAR_BG)));
        }
        if !count_text.is_empty() {
            bar_spans.push(Span::styled(
                count_text,
                Style::default()
                    .fg(Color::Indexed(215))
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
                    spans.extend(render_markdown_spans(&row.text, &phrase, &terms, style));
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
                    spans.extend(highlight_spans(&row.text, &phrase, &terms, code_style, false));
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
                    spans.extend(render_markdown_spans(&row.text, &phrase, &terms, quote_style));
                }
                RowKind::Blank => {}
                RowKind::Text => {
                    spans.extend(render_markdown_spans(
                        &row.text,
                        &phrase,
                        &terms,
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
    let pairs: &[(&str, &str)] = match app.focus {
        Focus::Sessions => &[
            ("↑↓/^jk", "move"),
            ("⏎", "resume"),
            ("Tab", "tool"),
            ("^T", "time"),
            ("^F", "dirs"),
            ("^/", "find"),
            ("Alt+jk", "scroll"),
            ("Esc", "clear/quit"),
        ],
        Focus::Folders => &[
            ("↑↓/jk", "move"),
            ("⏎", "filter"),
            ("Esc", "back"),
            ("^F", "close"),
        ],
        Focus::PreviewSearch => &[
            ("⏎/↓/^n", "next"),
            ("↑/^p", "prev"),
            ("Alt+jk", "scroll"),
            ("Esc", "back"),
        ],
    };

    let mut spans = vec![Span::raw(" ")];
    for (i, (key, desc)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(
            *key,
            Style::default().fg(COL_MUTED).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {desc}"), Style::default().fg(COL_DIM)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn tool_color(tool: Tool) -> Color {
    match tool {
        Tool::Claude => Color::Indexed(215),
        Tool::Codex => Color::Indexed(114),
        Tool::Agy => Color::Indexed(81),
        Tool::Omp => Color::Indexed(177),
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
fn render_markdown_spans(
    text: &str,
    phrase_lc: &str,
    terms: &[String],
    base_style: Style,
) -> Vec<Span<'static>> {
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

    let mut matched = vec![false; plain.len()];
    if !terms.is_empty() {
        let lower: Vec<char> = plain
            .iter()
            .map(|&c| c.to_lowercase().next().unwrap_or(c))
            .collect();
        if terms.len() > 1 {
            mark_exact(&lower, &phrase_lc.chars().collect::<Vec<_>>(), &mut matched);
        }
        for term in terms {
            let needle: Vec<char> = term.chars().collect();
            mark_exact(&lower, &needle, &mut matched);
        }
    }

    let hi = match_style();
    let bold_style = base_style.fg(Color::White).add_modifier(Modifier::BOLD);
    let inline_code_style = Style::default().fg(Color::Indexed(222)).bg(COL_SEL_BG);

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
    phrase_lc: &str,
    terms: &[String],
    base_style: Style,
    allow_fuzzy: bool,
) -> Vec<Span<'static>> {
    if terms.is_empty() || text.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars
        .iter()
        .map(|&c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let mut matched = vec![false; chars.len()];

    if terms.len() > 1 {
        mark_exact(&lower, &phrase_lc.chars().collect::<Vec<_>>(), &mut matched);
    }

    for term in terms {
        let needle: Vec<char> = term.chars().collect();
        if needle.is_empty() || needle.len() > lower.len() {
            continue;
        }
        let found_exact = mark_exact(&lower, &needle, &mut matched);
        if !found_exact
            && allow_fuzzy
            && let Some(positions) = search::fuzzy_positions(&lower, &needle)
        {
            for pos in positions {
                matched[pos] = true;
            }
        }
    }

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
        let terms = vec!["kredit".to_string()];
        let spans = highlight_spans(
            "Änderung Kreditrate",
            "kredit",
            &terms,
            Style::default(),
            false,
        );
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content, "Änderung ");
        assert_eq!(spans[1].content, "Kredit");
        assert_eq!(spans[1].style.bg, Some(COL_MATCH_BG));
        assert_eq!(spans[2].content, "rate");
    }

    #[test]
    fn highlights_full_phrase_continuously() {
        let terms = vec!["for".to_string(), "example".to_string()];
        let spans = highlight_spans(
            "use this for example here",
            "for example",
            &terms,
            Style::default(),
            false,
        );
        assert_eq!(spans[1].content, "for example");
        assert_eq!(spans[1].style.bg, Some(COL_MATCH_BG));
    }

    #[test]
    fn renders_inline_markdown_with_search_highlight() {
        let terms = vec!["graph".to_string()];
        let spans = render_markdown_spans(
            "**Problem:** color `graph` G",
            "graph",
            &terms,
            Style::default(),
        );
        let full: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(full, "Problem: color graph G");
        assert!(spans.iter().any(|s| s.content == "graph" && s.style.bg == Some(COL_MATCH_BG)));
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
        let terms = vec!["for".to_string(), "example".to_string()];
        let row = wrapped
            .find_row_for_loc(
                MatchLoc {
                    msg_idx: 1,
                    line_idx: 1,
                },
                "for example",
                &terms,
            )
            .expect("should find exact row");
        assert!(wrapped.rows[row].text.contains("example"));
    }

    #[test]
    fn finds_and_cycles_matches_within_session() {
        let msgs = vec![
            PreviewMessage {
                is_user: true,
                text: "first foo line\nsecond line".to_string(),
            },
            PreviewMessage {
                is_user: false,
                text: "another foo match here".to_string(),
            },
        ];
        let wrapped = WrappedPreview::build(0, &msgs, 40);
        let rows = wrapped.find_all_rows("foo", &["foo".to_string()]);
        assert_eq!(rows.len(), 2);
        assert!(wrapped.rows[rows[0]].text.contains("first foo"));
        assert!(wrapped.rows[rows[1]].text.contains("another foo"));
    }

    #[test]
    fn ctrl_slash_unix_encoding_enters_preview_search() {
        let s = Session::new(
            "1".to_string(),
            Tool::Claude,
            "Test".to_string(),
            None,
            None,
            PathBuf::from("/tmp/s.jsonl"),
            vec![PreviewMessage {
                is_user: true,
                text: "hello".to_string(),
            }],
        );
        let mut app = App::new(vec![s], PathBuf::from("/tmp"), String::new(), None);
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::PreviewSearch);
    }
}
