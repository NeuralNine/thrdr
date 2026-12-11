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

/// Filter and rank sessions using pre-lowercased fields (zero per-keystroke body lowercasing).
pub fn search(sessions: &[Session], query: &str, filters: &Filters) -> Vec<SearchHit> {
    let phrase_lc = query.trim().to_lowercase();
    let terms: Vec<String> = phrase_lc.split_whitespace().map(ToOwned::to_owned).collect();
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

        if terms.is_empty() {
            hits.push(SearchHit {
                index,
                score: 0,
                snippet: None,
                match_loc: None,
                tree_branch: None,
            });
            continue;
        }

        let title_lc = session.title_lc.as_str();
        let cwd_lc = session.cwd_lc.as_str();
        let tool_lc = session.tool.to_string();
        let id_lc = session.id_lc.as_str();
        let body_lc = session.searchable_lc.as_str();

        let mut score = 0u32;
        let mut all_matched = true;
        let mut matched_in_body_only = false;

        if terms.len() > 1 {
            if title_lc.contains(&phrase_lc) {
                score += 60;
            }
            if body_lc.contains(&phrase_lc) {
                score += 40;
            }
        }

        for term in &terms {
            let title_exact = title_lc.contains(term.as_str());
            let title_fuzzy = if title_exact {
                None
            } else {
                fuzzy_score(title_lc, term)
            };
            let cwd_exact = cwd_lc.contains(term.as_str());
            let cwd_fuzzy = if cwd_exact {
                None
            } else {
                fuzzy_score(cwd_lc, term)
            };
            let tag_needle = term.trim_start_matches('#');
            let in_tags = !tag_needle.is_empty()
                && session.tags_lc.iter().any(|t| t.contains(tag_needle));
            let in_group = !session.group_lc.is_empty()
                && session.group_lc.contains(term.as_str());
            let in_meta = tool_lc.contains(term.as_str()) || id_lc.contains(term.as_str());
            let in_body = body_lc.contains(term.as_str());

            if !(title_exact
                || title_fuzzy.is_some()
                || cwd_exact
                || cwd_fuzzy.is_some()
                || in_tags
                || in_group
                || in_meta
                || in_body)
            {
                all_matched = false;
                break;
            }

            if title_exact {
                score += 30;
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
            if in_body {
                score += 3;
                if !title_exact && title_fuzzy.is_none() && !in_tags && !in_group {
                    matched_in_body_only = true;
                }
            }
        }

        if all_matched {
            let show_body_snippet =
                matched_in_body_only || (terms.len() > 1 && body_lc.contains(&phrase_lc));
            let (match_loc, snippet) = if show_body_snippet {
                match find_best_message_line(&session.messages, &phrase_lc, &terms) {
                    Some((loc, line)) => (
                        Some(loc),
                        Some(snippet_around(line, &phrase_lc, &terms, 90)),
                    ),
                    None => (None, None),
                }
            } else {
                (None, None)
            };
            hits.push(SearchHit {
                index,
                score,
                snippet,
                match_loc,
                tree_branch: None,
            });
        }
    }

    hits.sort_by(|a, b| {
        let pin_cmp = if filters.pin_starred {
            sessions[b.index].starred.cmp(&sessions[a.index].starred)
        } else {
            std::cmp::Ordering::Equal
        };
        pin_cmp
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| sessions[b.index].updated_at.cmp(&sessions[a.index].updated_at))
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
/// (1) full phrase, (2) all terms on one line, (3) longest term.
pub fn find_best_message_line<'a>(
    messages: &'a [PreviewMessage],
    phrase_lc: &str,
    terms: &[String],
) -> Option<(MatchLoc, &'a str)> {
    let mut all_terms_hit: Option<(MatchLoc, &'a str)> = None;
    let mut single_term_hit: Option<(MatchLoc, &'a str)> = None;
    let primary = terms
        .iter()
        .max_by_key(|t| t.len())
        .map(String::as_str)
        .unwrap_or(phrase_lc);

    for (msg_idx, msg) in messages.iter().enumerate() {
        for (line_idx, line) in msg.text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lc = trimmed.to_lowercase();
            let loc = MatchLoc { msg_idx, line_idx };
            if terms.len() > 1 && lc.contains(phrase_lc) {
                return Some((loc, trimmed));
            }
            if all_terms_hit.is_none() && terms.iter().all(|t| lc.contains(t.as_str())) {
                all_terms_hit = Some((loc, trimmed));
            }
            if single_term_hit.is_none() && lc.contains(primary) {
                single_term_hit = Some((loc, trimmed));
            }
        }
    }

    all_terms_hit.or(single_term_hit)
}

fn snippet_around(line: &str, phrase_lc: &str, terms: &[String], max_chars: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= max_chars {
        return line.to_string();
    }

    let lower: Vec<char> = chars
        .iter()
        .map(|&c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let needle: Vec<char> = if terms.len() > 1 {
        phrase_lc.chars().collect()
    } else {
        terms
            .iter()
            .max_by_key(|t| t.len())
            .map(|s| s.chars().collect())
            .unwrap_or_default()
    };

    let find_pos = |pat: &[char]| -> Option<usize> {
        if pat.is_empty() || pat.len() > lower.len() {
            return None;
        }
        (0..=lower.len() - pat.len()).find(|&i| lower[i..i + pat.len()] == *pat)
    };

    let match_pos = find_pos(&needle).or_else(|| {
        terms
            .iter()
            .find_map(|t| find_pos(&t.chars().collect::<Vec<_>>()))
    });

    let start = match match_pos {
        Some(pos) if pos + needle.len() > max_chars => pos.saturating_sub(25),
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
}
