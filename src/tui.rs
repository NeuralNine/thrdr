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
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};

use crate::model::{PreviewMessage, Session, Tool, shorten_path};
use crate::resume;
use crate::search::{self, Filters, MatchLoc, SearchHit};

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
    Text,
    Blank,
}

struct PreviewRow {
    kind: RowKind,
    text: String,
    loc: Option<MatchLoc>,
}

/// Pre-wrapped visual rows for one session at a specific pane width.
/// Because each `PreviewRow` is exactly 1 terminal row, `loc` maps 1:1 to exact scroll rows.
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
                (RowKind::RoleUser, "YOU")
            } else {
                (RowKind::RoleAssistant, "ASSISTANT")
            };
            rows.push(PreviewRow {
                kind,
                text: label.to_string(),
                loc: None,
            });

            for (line_idx, orig_line) in msg.text.lines().enumerate() {
                let loc = Some(MatchLoc { msg_idx, line_idx });
                let clean = orig_line.replace('\t', "  ");
                for chunk in wrap_text(&clean, wrap_w) {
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
            if row.kind != RowKind::Text {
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

/// Word-wrap a single line into visual chunks of at most `width` characters.
fn wrap_text(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    // Fast path: ASCII/short lines (byte len <= width implies char len <= width).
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
                Constraint::Percentage(38),
                Constraint::Percentage(40),
            ])
            .split(outer[1]);
        render_folders(frame, app, panes[0]);
        render_sessions(frame, app, panes[1]);
        render_preview(frame, app, panes[2]);
    } else {
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(outer[1]);
        render_sessions(frame, app, panes[0]);
        render_preview(frame, app, panes[1]);
    }

    render_footer(frame, app, outer[2]);
}

fn render_search_bar(frame: &mut Frame, app: &App, area: Rect) {
    let tool_label = match app.filters.tool {
        Some(t) => t.to_string(),
        None => "all".to_string(),
    };
    let folder_label = match &app.filters.cwd {
        Some(c) => shorten_path(c, Some(&app.home)),
        None => "all".to_string(),
    };

    let line = Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw(&app.query),
        Span::styled("▌", Style::default().fg(Color::Cyan)),
        Span::raw("   "),
        Span::styled(
            format!("tool:{tool_label}"),
            pill_style(app.filters.tool.is_some()),
        ),
        Span::raw(" "),
        Span::styled(
            format!("time:{}", app.filters.time_range.label()),
            pill_style(app.filters.time_range != search::TimeRange::All),
        ),
        Span::raw(" "),
        Span::styled(
            format!("dir:{folder_label}"),
            pill_style(app.filters.cwd.is_some()),
        ),
    ]);

    let title = format!(" thrdr ({}/{}) ", app.hits.len(), app.sessions.len());
    let widget = Paragraph::new(line).block(
        Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(border_style(app.focus == Focus::Sessions)),
    );
    frame.render_widget(widget, area);
}

fn render_folders(frame: &mut Frame, app: &mut App, area: Rect) {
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
                Span::styled(format!(" ({count})"), Style::default().fg(Color::DarkGray)),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Folders ")
                .border_style(border_style(app.focus == Focus::Folders)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );

    frame.render_stateful_widget(list, area, &mut app.folder_state);
}

fn render_sessions(frame: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Sessions ")
        .border_style(border_style(app.focus == Focus::Sessions));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.hits.is_empty() {
        return;
    }

    // Virtualize list: only build & highlight the ~20 rows actually visible on screen.
    let visible_items = (inner.height as usize / 2).max(1);
    if app.selected < app.list_scroll {
        app.list_scroll = app.selected;
    } else if app.selected >= app.list_scroll + visible_items {
        app.list_scroll = app.selected + 1 - visible_items;
    }

    let start = app.list_scroll;
    let end = (start + visible_items).min(app.hits.len());

    let phrase = app.query_phrase();
    let terms = app.query_terms();
    let mut lines = Vec::with_capacity((end - start) * 2);

    for (offset, hit) in app.hits[start..end].iter().enumerate() {
        let row_idx = start + offset;
        let is_sel = row_idx == app.selected;
        let s = &app.sessions[hit.index];

        let mut base = Style::default();
        let mut dim = Style::default().fg(Color::DarkGray);
        let mut badge = Style::default()
            .fg(tool_color(s.tool))
            .add_modifier(Modifier::BOLD);
        let marker = if is_sel {
            let sel_bg = Color::Indexed(236);
            base = base.bg(sel_bg).add_modifier(Modifier::BOLD);
            dim = Style::default().fg(Color::Gray).bg(sel_bg);
            badge = badge.bg(sel_bg);
            Span::styled("▎", Style::default().fg(Color::Cyan).bg(sel_bg))
        } else {
            Span::raw(" ")
        };

        let mut title_spans = vec![
            marker.clone(),
            Span::styled(format!("[{:<6}] ", s.tool), badge),
            Span::styled(format!("{} ", s.display_date()), dim),
        ];
        title_spans.extend(highlight_spans(&s.title, &phrase, &terms, base, true));

        let mut sub_spans = vec![marker, Span::styled("         ", dim)];
        if let Some(snippet) = &hit.snippet {
            sub_spans.push(Span::styled("↳ ", dim));
            sub_spans.extend(highlight_spans(snippet, &phrase, &terms, dim, false));
        } else {
            let cwd = s.short_cwd(Some(&app.home));
            sub_spans.extend(highlight_spans(&cwd, &phrase, &terms, dim, true));
        }

        lines.push(Line::from(title_spans));
        lines.push(Line::from(sub_spans));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_preview(frame: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Preview ")
        .border_style(border_style(app.focus == Focus::PreviewSearch));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(idx) = app.selected_session_idx() else {
        frame.render_widget(Paragraph::new("No matching sessions."), inner);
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
    let dim = Style::default().fg(Color::DarkGray);
    let bold = Style::default().add_modifier(Modifier::BOLD);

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
    let mut title_line = vec![Span::styled("Title: ", dim)];
    title_line.extend(highlight_spans(&s.title, &phrase, &terms, bold, !use_preview_query));

    let cwd_display = s.short_cwd(Some(&app.home));
    let mut dir_line = vec![Span::styled("Dir:   ", dim)];
    dir_line.extend(highlight_spans(
        &cwd_display,
        &phrase,
        &terms,
        Style::default(),
        !use_preview_query,
    ));

    let header = Paragraph::new(vec![
        Line::from(title_line),
        Line::from(dir_line),
        Line::from(vec![
            Span::styled("Run:   ", dim),
            Span::styled(
                resume::command_preview(s),
                Style::default().fg(tool_color(s.tool)),
            ),
        ]),
        Line::from(Span::styled("─".repeat(inner.width as usize), dim)),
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
            "  0/0".to_string()
        } else {
            format!("  {}/{}", app.preview_match_idx + 1, app.preview_matches.len())
        };
        let mut bar_spans = vec![
            Span::styled(
                "/ ",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::raw(&app.preview_query),
        ];
        if app.focus == Focus::PreviewSearch {
            bar_spans.push(Span::styled("▌", Style::default().fg(Color::Cyan)));
        }
        bar_spans.push(Span::styled(count_text, Style::default().fg(Color::Yellow)));
        frame.render_widget(
            Paragraph::new(Line::from(bar_spans)).style(Style::default().bg(Color::Indexed(235))),
            bar_area,
        );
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

    // Highlight ONLY the visible viewport rows (~30 lines) so frames stay instant.
    let visible_lines: Vec<Line> = wrapped.rows[start..end]
        .iter()
        .enumerate()
        .map(|(offset, row)| {
            let row_idx = start + offset;
            let mut spans = Vec::new();
            if use_preview_query {
                if active_match_row == Some(row_idx) {
                    spans.push(Span::styled("▎", Style::default().fg(Color::LightRed)));
                } else {
                    spans.push(Span::raw(" "));
                }
            }
            match row.kind {
                RowKind::RoleUser => spans.push(Span::styled(
                    row.text.as_str(),
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )),
                RowKind::RoleAssistant => spans.push(Span::styled(
                    row.text.as_str(),
                    Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
                )),
                RowKind::Blank => {}
                RowKind::Text => spans.extend(highlight_spans(
                    &row.text,
                    &phrase,
                    &terms,
                    Style::default(),
                    false,
                )),
            }
            Line::from(spans)
        })
        .collect();

    frame.render_widget(Paragraph::new(visible_lines), body_area);
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let text = match app.focus {
        Focus::Sessions => {
            " ↑↓/^jk move  Enter resume  Tab tool  ^T time  ^F folders  ^/ find  Alt+jk/↑↓ preview  Esc clear/quit "
        }
        Focus::Folders => " ↑↓/jk move  Enter filter folder  Esc back  ^F close ",
        Focus::PreviewSearch => {
            " type to find in session  Enter/↓/^n next  ↑/^p prev  Alt+jk/↑↓ scroll  Esc back "
        }
    };
    let footer = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, area);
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
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn pill_style(active: bool) -> Style {
    if active {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn match_style() -> Style {
    Style::default()
        .fg(Color::White)
        .bg(Color::Red)
        .add_modifier(Modifier::BOLD)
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
        assert_eq!(spans[1].style.bg, Some(Color::Red));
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
        assert_eq!(spans[1].style.bg, Some(Color::Red));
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
        // Crossterm decodes Unix 0x1F (Ctrl+/) as Ctrl+'7'.
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::PreviewSearch);
    }
}
