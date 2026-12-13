use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::model::{PreviewMessage, Session, Tool};

/// Time window filter for sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeRange {
    #[default]
    All,
    Day,
    Week,
    Month,
}

impl TimeRange {
    pub fn label(self) -> &'static str {
        match self {
            TimeRange::All => "all",
            TimeRange::Day => "24h",
            TimeRange::Week => "7d",
            TimeRange::Month => "30d",
        }
    }

    pub fn next(self) -> Self {
        match self {
            TimeRange::All => TimeRange::Day,
            TimeRange::Day => TimeRange::Week,
            TimeRange::Week => TimeRange::Month,
            TimeRange::Month => TimeRange::All,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            TimeRange::All => TimeRange::Month,
            TimeRange::Month => TimeRange::Week,
            TimeRange::Week => TimeRange::Day,
            TimeRange::Day => TimeRange::All,
        }
    }

    pub fn cutoff(self) -> Option<DateTime<Utc>> {
        let now = Utc::now();
        match self {
            TimeRange::All => None,
            TimeRange::Day => Some(now - Duration::hours(24)),
            TimeRange::Week => Some(now - Duration::days(7)),
            TimeRange::Month => Some(now - Duration::days(30)),
        }
    }
}

/// Active filters applied on top of the search query.
#[derive(Debug, Clone, Default)]
pub struct Filters {
    pub tool: Option<Tool>,
    pub time_range: TimeRange,
    pub cwd: Option<String>,
    pub tag: Option<String>,
    pub group: Option<String>,
    pub starred_only: bool,
    pub pin_starred: bool,
    pub include_subagents: bool,
}

impl Filters {
    pub fn is_active(&self) -> bool {
        self.tool.is_some()
            || self.time_range != TimeRange::All
            || self.cwd.is_some()
            || self.tag.is_some()
            || self.group.is_some()
            || self.starred_only
    }

    pub fn clear(&mut self) {
        self.tool = None;
        self.time_range = TimeRange::All;
        self.cwd = None;
        self.tag = None;
        self.group = None;
        self.starred_only = false;
    }
}

/// Exact location of a matched line inside `Session::messages`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchLoc {
    pub msg_idx: usize,
    pub line_idx: usize,
}

/// A matched session index with its relevance score and exact body match location.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub index: usize,
    pub score: u32,
    pub snippet: Option<String>,
    pub match_loc: Option<MatchLoc>,
    pub tree_branch: Option<char>,
}

/// Single parsed search atom: either an exact quoted phrase or an unquoted term.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryAtom {
    pub text_lc: String,
    pub exact: bool,
}

/// Boolean query AST supporting quotes, `AND`/`&&`, `OR`/`||`, and parentheses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryExpr {
    Atom(QueryAtom),
    And(Vec<QueryExpr>),
    Or(Vec<QueryExpr>),
}

impl QueryExpr {
    pub fn matches_text(&self, text_lc: &str) -> bool {
        match self {
            QueryExpr::Atom(atom) => text_lc.contains(atom.text_lc.as_str()),
            QueryExpr::And(parts) => parts.iter().all(|p| p.matches_text(text_lc)),
            QueryExpr::Or(parts) => parts.iter().any(|p| p.matches_text(text_lc)),
        }
    }
}

/// Parsed search query ready for session evaluation, preview search, and highlighting.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedQuery {
    pub expr: Option<QueryExpr>,
    pub atoms: Vec<QueryAtom>,
    pub plain_phrase: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Atom(QueryAtom),
    And,
    Or,
    LParen,
    RParen,
}

impl ParsedQuery {
    /// Parse a search query with support for `"exact phrases"`, `AND`/`&&`, `OR`/`||`, and `(...)`.
    /// Lowercase `and`/`or` are treated as regular search words; quotes force literal matching.
    pub fn parse(raw: &str) -> Self {
        let (tokens, has_syntax) = tokenize_query(raw);
        if tokens.is_empty() {
            return Self::default();
        }

        let mut atoms = Vec::new();
        for tok in &tokens {
            if let Token::Atom(atom) = tok {
                atoms.push(atom.clone());
            }
        }
        if atoms.is_empty() {
            return Self::default();
        }

        let mut parser = QueryParser {
            tokens: &tokens,
            pos: 0,
        };
        let expr = parser.parse_or();

        let plain_phrase = if !has_syntax && atoms.len() > 1 {
            Some(
                atoms
                    .iter()
                    .map(|a| a.text_lc.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        } else {
            None
        };

        Self {
            expr,
            atoms,
            plain_phrase,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.expr.is_none()
    }

    pub fn matches_expr(&self, text_lc: &str) -> bool {
        self.expr.as_ref().is_some_and(|e| e.matches_text(text_lc))
    }

    pub fn matches_any_atom(&self, text_lc: &str) -> bool {
        self.atoms
            .iter()
            .any(|a| text_lc.contains(a.text_lc.as_str()))
    }

    pub fn matches_full_phrase(&self, text_lc: &str) -> bool {
        self.plain_phrase
            .as_deref()
            .is_some_and(|p| text_lc.contains(p))
    }
}

fn tokenize_query(raw: &str) -> (Vec<Token>, bool) {
    let chars: Vec<char> = raw.chars().collect();
    let mut tokens = Vec::new();
    let mut has_syntax = false;
    let mut open_parens = 0usize;
    let mut i = 0usize;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }

        if chars[i] == '"' {
            has_syntax = true;
            i += 1;
            let mut phrase = String::new();
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '"' | '\\') {
                    phrase.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    i += 1;
                    break;
                }
                phrase.push(chars[i]);
                i += 1;
            }
            let lower = phrase.to_lowercase();
            if !lower.trim().is_empty() {
                tokens.push(Token::Atom(QueryAtom {
                    text_lc: lower,
                    exact: true,
                }));
            }
            continue;
        }

        if chars[i] == '(' {
            has_syntax = true;
            open_parens += 1;
            tokens.push(Token::LParen);
            i += 1;
            continue;
        }

        if chars[i] == ')' && open_parens > 0 {
            has_syntax = true;
            open_parens -= 1;
            tokens.push(Token::RParen);
            i += 1;
            continue;
        }

        if chars[i] == '&' && i + 1 < chars.len() && chars[i + 1] == '&' {
            has_syntax = true;
            tokens.push(Token::And);
            i += 2;
            continue;
        }

        if chars[i] == '|' && i + 1 < chars.len() && chars[i + 1] == '|' {
            has_syntax = true;
            tokens.push(Token::Or);
            i += 2;
            continue;
        }

        let mut word = String::new();
        let mut inner_parens = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if c.is_whitespace() || c == '"' {
                break;
            }
            if (c == '&' && i + 1 < chars.len() && chars[i + 1] == '&')
                || (c == '|' && i + 1 < chars.len() && chars[i + 1] == '|')
            {
                break;
            }
            if c == '(' {
                inner_parens += 1;
            } else if c == ')' {
                if inner_parens > 0 {
                    inner_parens -= 1;
                } else if open_parens > 0 {
                    break;
                }
            }
            word.push(c);
            i += 1;
        }

        if word == "AND" {
            has_syntax = true;
            tokens.push(Token::And);
        } else if word == "OR" {
            has_syntax = true;
            tokens.push(Token::Or);
        } else if !word.is_empty() {
            tokens.push(Token::Atom(QueryAtom {
                text_lc: word.to_lowercase(),
                exact: false,
            }));
        }
    }

    (tokens, has_syntax)
}

struct QueryParser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> QueryParser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn skip_operators(&mut self) {
        while matches!(self.peek(), Some(Token::And | Token::Or)) {
            self.pos += 1;
        }
    }

    fn parse_or(&mut self) -> Option<QueryExpr> {
        let first = loop {
            self.skip_operators();
            if matches!(self.peek(), None | Some(Token::RParen)) {
                return None;
            }
            if let Some(expr) = self.parse_and() {
                break expr;
            }
        };
        let mut branches = vec![first];

        while matches!(self.peek(), Some(Token::Or)) {
            self.pos += 1;
            self.skip_operators();
            if matches!(self.peek(), None | Some(Token::RParen)) {
                break;
            }
            if let Some(rhs) = self.parse_and() {
                branches.push(rhs);
            }
        }

        if branches.len() == 1 {
            Some(branches.into_iter().next().unwrap())
        } else {
            Some(QueryExpr::Or(branches))
        }
    }

    fn parse_and(&mut self) -> Option<QueryExpr> {
        let mut parts = Vec::new();
        loop {
            while matches!(self.peek(), Some(Token::And)) {
                self.pos += 1;
            }
            if matches!(self.peek(), None | Some(Token::Or | Token::RParen)) {
                break;
            }
            match self.parse_primary() {
                Some(expr) => parts.push(expr),
                None => break,
            }
        }
        if parts.is_empty() {
            None
        } else if parts.len() == 1 {
            Some(parts.into_iter().next().unwrap())
        } else {
            Some(QueryExpr::And(parts))
        }
    }

    fn parse_primary(&mut self) -> Option<QueryExpr> {
        match self.peek()?.clone() {
            Token::Atom(atom) => {
                self.pos += 1;
                Some(QueryExpr::Atom(atom))
            }
            Token::LParen => {
                self.pos += 1;
                let inner = self.parse_or();
                if matches!(self.peek(), Some(Token::RParen)) {
                    self.pos += 1;
                }
                match inner {
                    Some(expr) => Some(expr),
                    None => self.parse_primary(),
                }
            }
            Token::And | Token::Or | Token::RParen => None,
        }
    }
}

struct SessionEval {
    score: u32,
    body_only: bool,
    matched_atoms: Vec<QueryAtom>,
}

fn eval_atom_on_session(atom: &QueryAtom, session: &Session, tool_lc: &str) -> Option<SessionEval> {
    let term = atom.text_lc.as_str();
    let title_lc = session.title_lc.as_str();
    let cwd_lc = session.cwd_lc.as_str();
    let id_lc = session.id_lc.as_str();
    let body_lc = session.searchable_lc.as_str();

    let title_exact = title_lc.contains(term);
    let title_fuzzy = if title_exact || atom.exact {
        None
    } else {
        fuzzy_score(title_lc, term)
    };
    let cwd_exact = cwd_lc.contains(term);
    let cwd_fuzzy = if cwd_exact || atom.exact {
        None
    } else {
        fuzzy_score(cwd_lc, term)
    };
    let tag_needle = term.trim_start_matches('#');
    let in_tags = !tag_needle.is_empty() && session.tags_lc.iter().any(|t| t.contains(tag_needle));
    let in_group = !session.group_lc.is_empty() && session.group_lc.contains(term);
    let in_meta = tool_lc.contains(term) || id_lc.contains(term);
    let in_body = body_lc.contains(term);

    if !(title_exact
        || title_fuzzy.is_some()
        || cwd_exact
        || cwd_fuzzy.is_some()
        || in_tags
        || in_group
        || in_meta
        || in_body)
    {
        return None;
    }

    let mut score = 0u32;
    if title_exact {
        score += if atom.exact { 40 } else { 30 };
    } else if let Some(fs) = title_fuzzy {
        score += 10 + fs.min(15);
    }
    if in_tags || in_group {
        score += 25;
    }
    if cwd_exact {
        score += 12;
    } else if let Some(fs) = cwd_fuzzy {
        score += 4 + fs.min(6);
    }
    if in_meta {
        score += 6;
    }
    let mut body_only = false;
    if in_body {
        score += if atom.exact { 6 } else { 3 };
        if !title_exact && title_fuzzy.is_none() && !in_tags && !in_group {
            body_only = true;
        }
    }

    Some(SessionEval {
        score,
        body_only,
        matched_atoms: vec![atom.clone()],
    })
}

fn eval_expr_on_session(expr: &QueryExpr, session: &Session, tool_lc: &str) -> Option<SessionEval> {
    match expr {
        QueryExpr::Atom(atom) => eval_atom_on_session(atom, session, tool_lc),
        QueryExpr::And(parts) => {
            let mut score = 0u32;
            let mut body_only = false;
            let mut matched_atoms = Vec::new();
            for part in parts {
                let res = eval_expr_on_session(part, session, tool_lc)?;
                score += res.score;
                body_only |= res.body_only;
                matched_atoms.extend(res.matched_atoms);
            }
            Some(SessionEval {
                score,
                body_only,
                matched_atoms,
            })
        }
        QueryExpr::Or(parts) => {
            let mut best_score = 0u32;
            let mut match_count = 0u32;
            let mut body_only = false;
            let mut matched_atoms = Vec::new();
            for part in parts {
                if let Some(res) = eval_expr_on_session(part, session, tool_lc) {
                    best_score = best_score.max(res.score);
                    match_count += 1;
                    body_only |= res.body_only;
                    matched_atoms.extend(res.matched_atoms);
                }
            }
            if match_count == 0 {
                None
            } else {
                Some(SessionEval {
                    score: best_score + (match_count - 1) * 4,
                    body_only,
                    matched_atoms,
                })
            }
        }
    }
}

/// Filter and rank sessions using pre-lowercased fields (zero per-keystroke body lowercasing).
pub fn search(sessions: &[Session], query: &str, filters: &Filters) -> Vec<SearchHit> {
    let parsed = ParsedQuery::parse(query);
    let cutoff = filters.time_range.cutoff();

    let mut hits = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        if !filters.include_subagents && session.is_subagent() {
            continue;
        }
        if let Some(tool) = filters.tool
            && session.tool != tool
        {
            continue;
        }
        if let Some(min_ts) = cutoff
            && session.updated_at.is_none_or(|ts| ts < min_ts)
        {
            continue;
        }
        if let Some(target_cwd) = &filters.cwd
            && session.cwd.as_deref() != Some(target_cwd.as_str())
        {
            continue;
        }
        if let Some(target_tag) = &filters.tag
            && !session.tags.iter().any(|t| t == target_tag)
        {
            continue;
        }
        if let Some(target_group) = &filters.group
            && !session
                .group
                .as_deref()
                .is_some_and(|g| g.eq_ignore_ascii_case(target_group))
        {
            continue;
        }
        if filters.starred_only && !session.starred {
            continue;
        }

        let Some(expr) = &parsed.expr else {
            hits.push(SearchHit {
                index,
                score: 0,
                snippet: None,
                match_loc: None,
                tree_branch: None,
            });
            continue;
        };

        let title_lc = session.title_lc.as_str();
        let tool_lc = session.tool.to_string();
        let body_lc = session.searchable_lc.as_str();

        let Some(mut eval) = eval_expr_on_session(expr, session, &tool_lc) else {
            continue;
        };

        let phrase_in_body = parsed
            .plain_phrase
            .as_deref()
            .is_some_and(|p| body_lc.contains(p));
        if let Some(phrase) = &parsed.plain_phrase {
            if title_lc.contains(phrase.as_str()) {
                eval.score += 60;
            }
            if phrase_in_body {
                eval.score += 40;
            }
        }

        let show_body_snippet = eval.body_only || phrase_in_body;
        let (match_loc, snippet) = if show_body_snippet {
            let line_query = ParsedQuery {
                expr: parsed.expr.clone(),
                atoms: eval.matched_atoms,
                plain_phrase: parsed.plain_phrase.clone(),
            };
            match find_best_message_line(&session.messages, &line_query) {
                Some((loc, line)) => (Some(loc), Some(snippet_around(line, &line_query, 90))),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        hits.push(SearchHit {
            index,
            score: eval.score,
            snippet,
            match_loc,
            tree_branch: None,
        });
    }

    hits.sort_by(|a, b| {
        let pin_cmp = if filters.pin_starred {
            sessions[b.index].starred.cmp(&sessions[a.index].starred)
        } else {
            std::cmp::Ordering::Equal
        };
        pin_cmp.then_with(|| b.score.cmp(&a.score)).then_with(|| {
            sessions[b.index]
                .updated_at
                .cmp(&sessions[a.index].updated_at)
        })
    });
    nest_subagent_hits(sessions, hits)
}

/// Group subagent hits directly underneath their matching parent session.
fn nest_subagent_hits(sessions: &[Session], hits: Vec<SearchHit>) -> Vec<SearchHit> {
    if !hits.iter().any(|h| sessions[h.index].is_subagent()) {
        return hits;
    }

    let parents_present: HashSet<(Tool, &str)> = hits
        .iter()
        .filter_map(|h| {
            let s = &sessions[h.index];
            (!s.is_subagent()).then_some((s.tool, s.id.as_str()))
        })
        .collect();

    let mut children_by_parent: HashMap<(Tool, String), Vec<SearchHit>> = HashMap::new();
    let mut top_level = Vec::with_capacity(hits.len());

    for hit in hits {
        let s = &sessions[hit.index];
        if let Some(pid) = &s.parent_id
            && parents_present.contains(&(s.tool, pid.as_str()))
        {
            children_by_parent
                .entry((s.tool, pid.clone()))
                .or_default()
                .push(hit);
            continue;
        }
        top_level.push(hit);
    }

    let total = top_level.len() + children_by_parent.values().map(Vec::len).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    for hit in top_level {
        let s = &sessions[hit.index];
        let key = (s.tool, s.id.clone());
        out.push(hit);
        if let Some(children) = children_by_parent.remove(&key) {
            let len = children.len();
            for (i, mut child) in children.into_iter().enumerate() {
                child.tree_branch = Some(if i + 1 == len { '└' } else { '├' });
                out.push(child);
            }
        }
    }
    out
}

/// Tight ordered-character fuzzy match.
/// Rejects scattered single-letter hits across unrelated words.
pub fn fuzzy_positions(haystack: &[char], needle: &[char]) -> Option<Vec<usize>> {
    if needle.len() < 3 || needle.len() > haystack.len() {
        return None;
    }
    let max_span = needle.len() * 2 + 2;
    let mut best: Option<(usize, Vec<usize>)> = None;

    for start in 0..haystack.len() {
        if haystack[start] != needle[0] {
            continue;
        }
        let mut positions = Vec::with_capacity(needle.len());
        positions.push(start);
        let mut cursor = 1;
        let limit = (start + max_span).min(haystack.len());

        for (idx, &ch) in haystack.iter().enumerate().take(limit).skip(start + 1) {
            if ch == needle[cursor] {
                positions.push(idx);
                cursor += 1;
                if cursor == needle.len() {
                    let span = idx - start + 1;
                    if best.as_ref().is_none_or(|(b_span, _)| span < *b_span) {
                        best = Some((span, positions));
                    }
                    break;
                }
            }
        }
    }

    best.map(|(_, pos)| pos)
}

fn fuzzy_score(haystack: &str, needle: &str) -> Option<u32> {
    if needle.len() < 3 {
        return None;
    }
    let h: Vec<char> = haystack.chars().collect();
    let n: Vec<char> = needle.chars().collect();
    let pos = fuzzy_positions(&h, &n)?;
    let span = pos.last().unwrap() - pos[0] + 1;
    let tightness = (n.len() * 2 + 3).saturating_sub(span) as u32;
    Some(tightness.max(1))
}

/// Find the exact `(msg_idx, line_idx)` and trimmed text matching:
/// (1) full plain phrase, (2) full boolean expression on one line, (3) longest matching atom.
pub fn find_best_message_line<'a>(
    messages: &'a [PreviewMessage],
    query: &ParsedQuery,
) -> Option<(MatchLoc, &'a str)> {
    if query.is_empty() {
        return None;
    }

    let mut expr_hit: Option<(MatchLoc, &'a str)> = None;
    let mut best_atom_hit: Option<(usize, MatchLoc, &'a str)> = None;

    for (msg_idx, msg) in messages.iter().enumerate() {
        for (line_idx, line) in msg.text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lc = trimmed.to_lowercase();
            let loc = MatchLoc { msg_idx, line_idx };
            if query.matches_full_phrase(&lc) {
                return Some((loc, trimmed));
            }
            if expr_hit.is_none() && query.matches_expr(&lc) {
                expr_hit = Some((loc, trimmed));
            }
            if let Some(len) = query
                .atoms
                .iter()
                .filter(|a| lc.contains(a.text_lc.as_str()))
                .map(|a| a.text_lc.len())
                .max()
                && best_atom_hit.is_none_or(|(best_len, _, _)| len > best_len)
            {
                best_atom_hit = Some((len, loc, trimmed));
            }
        }
    }

    expr_hit.or_else(|| best_atom_hit.map(|(_, loc, line)| (loc, line)))
}

fn snippet_around(line: &str, query: &ParsedQuery, max_chars: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= max_chars {
        return line.to_string();
    }

    let lower: Vec<char> = chars
        .iter()
        .map(|&c| c.to_lowercase().next().unwrap_or(c))
        .collect();

    let find_pos = |pat: &[char]| -> Option<usize> {
        if pat.is_empty() || pat.len() > lower.len() {
            return None;
        }
        (0..=lower.len() - pat.len()).find(|&i| lower[i..i + pat.len()] == *pat)
    };

    let mut ordered_needles: Vec<Vec<char>> = Vec::new();
    if let Some(phrase) = &query.plain_phrase {
        ordered_needles.push(phrase.chars().collect());
    }
    let mut sorted_atoms: Vec<&QueryAtom> = query.atoms.iter().collect();
    sorted_atoms.sort_by_key(|a| std::cmp::Reverse(a.text_lc.len()));
    for atom in sorted_atoms {
        ordered_needles.push(atom.text_lc.chars().collect());
    }

    let found = ordered_needles
        .iter()
        .find_map(|pat| find_pos(pat).map(|pos| (pos, pat.len())));

    let start = match found {
        Some((pos, len)) if pos + len > max_chars => pos.saturating_sub(25),
        _ => 0,
    };
    let end = (start + max_chars).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn sample_session(id: &str, title: &str, body: &str) -> Session {
        let messages = if body.is_empty() {
            Vec::new()
        } else {
            vec![PreviewMessage {
                is_user: true,
                text: body.to_string(),
            }]
        };
        Session::new(
            id.to_string(),
            Tool::Claude,
            title.to_string(),
            Some("/tmp/project".to_string()),
            None,
            PathBuf::from("/tmp/s.jsonl"),
            messages,
        )
    }

    #[test]
    fn ranks_title_matches_above_body_matches() {
        let sessions = vec![
            sample_session("1", "Random chat", "let us build a rust cli"),
            sample_session("2", "Rust CLI setup", "hello world"),
        ];
        let hits = search(&sessions, "rust cli", &Filters::default());
        assert_eq!(hits.len(), 2);
        assert_eq!(sessions[hits[0].index].id, "2");
        assert!(hits[1].snippet.is_some());
    }

    #[test]
    fn fuzzy_matches_abbreviated_word_but_rejects_scattered_letters() {
        let sessions = vec![
            sample_session("1", "Flask todo app", ""),
            sample_session("2", "Fehlende Produkt-IDs bei BERT4Rec", ""),
        ];
        let flask_hits = search(&sessions, "flsk", &Filters::default());
        assert_eq!(flask_hits.len(), 1);
        assert_eq!(sessions[flask_hits[0].index].id, "1");

        let scattered = search(&sessions, "for", &Filters::default());
        assert!(scattered.is_empty());
    }

    #[test]
    fn prefers_exact_phrase_over_split_terms() {
        let sessions = vec![
            sample_session("1", "Split", "for each vertex\nexample graph"),
            sample_session("2", "Phrase", "line zero\nhere is one for example"),
        ];
        let hits = search(&sessions, "for example", &Filters::default());
        assert_eq!(sessions[hits[0].index].id, "2");
        assert_eq!(
            hits[0].match_loc,
            Some(MatchLoc {
                msg_idx: 0,
                line_idx: 1
            })
        );
    }

    #[test]
    fn nests_subagents_under_parent_thread() {
        let parent = sample_session("p1", "Main thread", "");
        let child1 = sample_session("c1", "First task", "").with_parent(Some("p1".to_string()));
        let child2 = sample_session("c2", "Second task", "").with_parent(Some("p1".to_string()));
        let other = sample_session("p2", "Other thread", "");

        let sessions = vec![child1, parent, other, child2];
        let hidden = search(&sessions, "", &Filters::default());
        assert_eq!(hidden.len(), 2);

        let filters = Filters {
            include_subagents: true,
            ..Filters::default()
        };
        let hits = search(&sessions, "", &filters);
        let ids: Vec<&str> = hits.iter().map(|h| sessions[h.index].id.as_str()).collect();
        assert_eq!(ids, vec!["p1", "c1", "c2", "p2"]);
        assert_eq!(hits[0].tree_branch, None);
        assert_eq!(hits[1].tree_branch, Some('├'));
        assert_eq!(hits[2].tree_branch, Some('└'));
        assert_eq!(hits[3].tree_branch, None);
    }

    #[test]
    fn pins_and_filters_starred_sessions() {
        let now = Utc::now();
        let mut old_starred = sample_session("s1", "Older starred chat", "rust build");
        old_starred.updated_at = Some(now - Duration::days(10));
        old_starred.set_starred(true);

        let mut newer_plain = sample_session("s2", "Rust build newest", "rust build");
        newer_plain.updated_at = Some(now);

        let mut mid_starred = sample_session("s3", "Mid starred chat", "other");
        mid_starred.updated_at = Some(now - Duration::days(2));
        mid_starred.set_starred(true);

        let sessions = vec![old_starred, newer_plain, mid_starred];

        // Pinning enabled: starred sessions always appear first (sorted by recency among themselves).
        let pinned = Filters {
            pin_starred: true,
            ..Filters::default()
        };
        let hits = search(&sessions, "", &pinned);
        let ids: Vec<&str> = hits.iter().map(|h| sessions[h.index].id.as_str()).collect();
        assert_eq!(ids, vec!["s3", "s1", "s2"]);

        // Pinning enabled while searching: matching starred hit stays above higher-scoring unstarred hit.
        let search_hits = search(&sessions, "rust build", &pinned);
        let search_ids: Vec<&str> = search_hits
            .iter()
            .map(|h| sessions[h.index].id.as_str())
            .collect();
        assert_eq!(search_ids, vec!["s1", "s2"]);

        // Pinning disabled: sorted purely by recency / score.
        let unpinned = Filters {
            pin_starred: false,
            ..Filters::default()
        };
        let unpinned_hits = search(&sessions, "", &unpinned);
        let unpinned_ids: Vec<&str> = unpinned_hits
            .iter()
            .map(|h| sessions[h.index].id.as_str())
            .collect();
        assert_eq!(unpinned_ids, vec!["s2", "s3", "s1"]);

        // Starred-only filter returns only starred sessions.
        let starred_only = Filters {
            starred_only: true,
            pin_starred: true,
            ..Filters::default()
        };
        assert!(starred_only.is_active());
        let only_hits = search(&sessions, "", &starred_only);
        let only_ids: Vec<&str> = only_hits
            .iter()
            .map(|h| sessions[h.index].id.as_str())
            .collect();
        assert_eq!(only_ids, vec!["s3", "s1"]);
    }

    #[test]
    fn filters_and_searches_by_group() {
        let mut s1 = sample_session("1", "Invoice draft", "taxes");
        s1.set_group(Some("Business".to_string()));
        let mut s2 = sample_session("2", "Video script", "youtube");
        s2.set_group(Some("NeuralNine".to_string()));
        let s3 = sample_session("3", "Misc notes", "general");
        let sessions = vec![s1, s2, s3];

        let biz = Filters {
            group: Some("business".to_string()),
            ..Filters::default()
        };
        assert!(biz.is_active());
        let hits = search(&sessions, "", &biz);
        assert_eq!(hits.len(), 1);
        assert_eq!(sessions[hits[0].index].id, "1");

        // Searching by group name from All view also matches.
        let q_hits = search(&sessions, "neuralnine", &Filters::default());
        assert_eq!(q_hits.len(), 1);
        assert_eq!(sessions[q_hits[0].index].id, "2");
    }

    #[test]
    fn supports_exact_quoted_phrases_and_boolean_operators() {
        let s1 = sample_session("1", "Rust CLI", "setup local server with fast api");
        let s2 = sample_session("2", "Python notes", "using rust and python together");
        let s3 = sample_session("3", "Local only", "local setup for python or go");
        let s4 = sample_session("4", "Fuzzy trap", "Flask todo app with server");
        let sessions = vec![s1, s2, s3, s4];

        // Exact quoted phrase requires contiguous match (no split terms, no fuzzy).
        let exact_ok = search(&sessions, "\"local server\"", &Filters::default());
        assert_eq!(exact_ok.len(), 1);
        assert_eq!(sessions[exact_ok[0].index].id, "1");

        let exact_no_fuzzy = search(&sessions, "\"flsk\"", &Filters::default());
        assert!(exact_no_fuzzy.is_empty());

        // Uppercase OR / || matches either branch; lowercase "or" is a literal word.
        let or_upper = search(&sessions, "cli OR \"local setup\"", &Filters::default());
        let or_upper_ids: Vec<&str> = or_upper
            .iter()
            .map(|h| sessions[h.index].id.as_str())
            .collect();
        assert_eq!(or_upper_ids.len(), 2);
        assert!(or_upper_ids.contains(&"1"));
        assert!(or_upper_ids.contains(&"3"));

        let or_pipe = search(&sessions, "cli || \"local setup\"", &Filters::default());
        assert_eq!(or_pipe.len(), 2);

        let or_lower = search(&sessions, "python or go", &Filters::default());
        assert_eq!(or_lower.len(), 1);
        assert_eq!(sessions[or_lower[0].index].id, "3");

        // Uppercase AND / && joins conditions; lowercase "and" and quoted "OR" match literally.
        let and_upper = search(&sessions, "rust AND python", &Filters::default());
        assert_eq!(and_upper.len(), 1);
        assert_eq!(sessions[and_upper[0].index].id, "2");

        let and_amp = search(&sessions, "rust && python", &Filters::default());
        assert_eq!(and_amp.len(), 1);
        assert_eq!(sessions[and_amp[0].index].id, "2");

        let literal_and = search(&sessions, "rust and python", &Filters::default());
        assert_eq!(literal_and.len(), 1);
        assert_eq!(sessions[literal_and[0].index].id, "2");

        let quoted_or = search(&sessions, "\"python OR go\"", &Filters::default());
        assert_eq!(quoted_or.len(), 1);
        assert_eq!(sessions[quoted_or[0].index].id, "3");

        // Parentheses + precedence: (A OR B) && C vs A OR B C.
        let grouped = search(
            &sessions,
            "(\"rust\" || flask) && server",
            &Filters::default(),
        );
        let grouped_ids: Vec<&str> = grouped
            .iter()
            .map(|h| sessions[h.index].id.as_str())
            .collect();
        assert_eq!(grouped_ids.len(), 2);
        assert!(grouped_ids.contains(&"1"));
        assert!(grouped_ids.contains(&"4"));

        // Incomplete trailing operator / unclosed quote while typing degrades gracefully.
        let trailing_or = search(&sessions, "Flask OR ", &Filters::default());
        assert_eq!(trailing_or.len(), 1);
        assert_eq!(sessions[trailing_or[0].index].id, "4");

        let unclosed_quote = search(&sessions, "\"local serv", &Filters::default());
        assert_eq!(unclosed_quote.len(), 1);
        assert_eq!(sessions[unclosed_quote[0].index].id, "1");

        // Empty parens or empty quotes before OR must not swallow the right-hand branch.
        let empty_parens_or = search(&sessions, "() OR Flask", &Filters::default());
        assert_eq!(empty_parens_or.len(), 1);
        assert_eq!(sessions[empty_parens_or[0].index].id, "4");

        let empty_quotes_parens_or = search(&sessions, "(\"\") OR Flask", &Filters::default());
        assert_eq!(empty_quotes_parens_or.len(), 1);
        assert_eq!(sessions[empty_quotes_parens_or[0].index].id, "4");
    }
}
