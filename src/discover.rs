use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::Value;
use walkdir::WalkDir;

use crate::model::{PreviewMessage, Session, Tool};

/// Discover all sessions across every supported tool, sorted newest-first.
pub fn load_all(home: &Path, filter: Option<Tool>) -> Vec<Session> {
    let mut sessions = Vec::new();

    if filter.is_none() || filter == Some(Tool::Claude) {
        sessions.extend(load_claude(home));
    }
    if filter.is_none() || filter == Some(Tool::Codex) {
        sessions.extend(load_codex(home));
    }
    if filter.is_none() || filter == Some(Tool::Agy) {
        sessions.extend(load_agy(home));
    }
    if filter.is_none() || filter == Some(Tool::Omp) {
        sessions.extend(load_omp(home));
    }

    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    sessions
}

fn load_claude(home: &Path) -> Vec<Session> {
    let base = home.join(".claude").join("projects");
    if !base.is_dir() {
        return Vec::new();
    }

    let mut sessions = Vec::new();
    // Depth 2 matches ~/.claude/projects/<project>/<session>.jsonl and skips subagents/.
    for entry in WalkDir::new(&base)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(session) = parse_claude_file(path) {
            sessions.push(session);
        }
    }
    sessions
}

fn parse_claude_file(path: &Path) -> Option<Session> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut custom_title: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut first_user_msg: Option<String> = None;
    let mut slug: Option<String> = None;
    let mut messages: Vec<PreviewMessage> = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("\"type\":\"user\"")
            && !line.contains("\"type\":\"assistant\"")
            && !line.contains("\"type\":\"custom-title\"")
            && !line.contains("\"type\":\"ai-title\"")
        {
            continue;
        }
        if line.contains("\"type\":\"tool_result\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if id.is_none() {
            id = str_field(&val, "sessionId");
        }
        if cwd.is_none() {
            cwd = str_field(&val, "cwd");
        }
        if slug.is_none() {
            slug = str_field(&val, "slug");
        }
        if let Some(ts) = str_field(&val, "timestamp").and_then(|s| parse_ts(&s)) {
            update_latest(&mut updated_at, ts);
        }

        match val.get("type").and_then(Value::as_str) {
            Some("custom-title") => {
                if let Some(t) = str_field(&val, "customTitle") {
                    custom_title = Some(t);
                }
            }
            Some("ai-title") => {
                if let Some(t) = str_field(&val, "aiTitle") {
                    ai_title = Some(t);
                }
            }
            Some(kind @ ("user" | "assistant")) => {
                if let Some(content) = val.get("message").and_then(|m| m.get("content")) {
                    let text = extract_text_blocks(content);
                    if !text.is_empty() && !is_boilerplate(&text) {
                        let is_user = kind == "user";
                        if is_user && first_user_msg.is_none() {
                            first_user_msg = Some(text.clone());
                        }
                        messages.push(PreviewMessage { is_user, text });
                    }
                }
            }
            _ => {}
        }
    }

    let title = custom_title
        .or(ai_title)
        .or(first_user_msg)
        .or(slug)
        .map(|s| clean_title(&s, 80))
        .unwrap_or_else(|| "(untitled)".to_string());

    if messages.is_empty() && title == "(untitled)" {
        return None;
    }

    Some(Session::new(
        id.unwrap_or_else(|| file_stem(path)),
        Tool::Claude,
        title,
        cwd,
        updated_at.or_else(|| file_mtime(path)),
        path.to_path_buf(),
        messages,
    ))
}

fn load_codex(home: &Path) -> Vec<Session> {
    let codex_dir = home.join(".codex");
    if !codex_dir.is_dir() {
        return Vec::new();
    }

    let titles = load_codex_title_index(&codex_dir.join("session_index.jsonl"));
    let mut sessions = Vec::new();

    for sub in ["sessions", "archived_sessions"] {
        let dir = codex_dir.join(sub);
        if !dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&dir).into_iter().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(session) = parse_codex_file(path, &titles) {
                sessions.push(session);
            }
        }
    }
    sessions
}

fn load_codex_title_index(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(file) = File::open(path) else {
        return map;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let (Some(id), Some(name)) = (str_field(&val, "id"), str_field(&val, "thread_name")) {
            map.insert(id, name);
        }
    }
    map
}

fn parse_codex_file(path: &Path, titles: &HashMap<String, String>) -> Option<Session> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut first_user_msg: Option<String> = None;
    let mut messages: Vec<PreviewMessage> = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let is_meta = line.contains("\"type\":\"session_meta\"");
        let is_chat = line.contains("\"type\":\"response_item\"")
            && line.contains("\"type\":\"message\"")
            && (line.contains("\"role\":\"user\"") || line.contains("\"role\":\"assistant\""));
        if !is_meta && !is_chat {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(ts) = str_field(&val, "timestamp").and_then(|s| parse_ts(&s)) {
            update_latest(&mut updated_at, ts);
        }

        match val.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(payload) = val.get("payload") {
                    if id.is_none() {
                        id = str_field(payload, "id").or_else(|| str_field(payload, "session_id"));
                    }
                    if cwd.is_none() {
                        cwd = str_field(payload, "cwd");
                    }
                    if let Some(ts) = str_field(payload, "timestamp").and_then(|s| parse_ts(&s)) {
                        update_latest(&mut updated_at, ts);
                    }
                }
            }
            Some("response_item") => {
                let Some(payload) = val.get("payload") else {
                    continue;
                };
                if payload.get("type").and_then(Value::as_str) != Some("message") {
                    continue;
                }
                let role = payload.get("role").and_then(Value::as_str);
                if !matches!(role, Some("user" | "assistant")) {
                    continue;
                }
                if let Some(content) = payload.get("content") {
                    let text = extract_text_blocks(content);
                    if !text.is_empty() && !is_boilerplate(&text) {
                        let is_user = role == Some("user");
                        if is_user && first_user_msg.is_none() {
                            first_user_msg = Some(text.clone());
                        }
                        messages.push(PreviewMessage { is_user, text });
                    }
                }
            }
            _ => {}
        }
    }

    let id = id.unwrap_or_else(|| file_stem(path));
    let title = titles
        .get(&id)
        .cloned()
        .or(first_user_msg)
        .map(|s| clean_title(&s, 80))
        .unwrap_or_else(|| "(untitled)".to_string());

    if messages.is_empty() && title == "(untitled)" {
        return None;
    }

    Some(Session::new(
        id,
        Tool::Codex,
        title,
        cwd,
        updated_at.or_else(|| file_mtime(path)),
        path.to_path_buf(),
        messages,
    ))
}

fn load_agy(home: &Path) -> Vec<Session> {
    let mut sessions = Vec::new();
    let roots = [
        home.join(".gemini").join("antigravity-cli").join("brain"),
        home.join(".gemini").join("antigravity").join("brain"),
    ];

    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let transcript = dir
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if transcript.is_file()
                && let Some(session) = parse_agy_file(&dir, &transcript)
            {
                sessions.push(session);
            }
        }
    }
    sessions
}

fn parse_agy_file(dir: &Path, transcript: &Path) -> Option<Session> {
    let file = File::open(transcript).ok()?;
    let reader = BufReader::new(file);

    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut first_user_msg: Option<String> = None;
    let mut messages: Vec<PreviewMessage> = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("\"USER_INPUT\"") && !line.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(ts) = str_field(&val, "created_at").and_then(|s| parse_ts(&s)) {
            update_latest(&mut updated_at, ts);
        }

        match val.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                if let Some(raw) = str_field(&val, "content") {
                    let text = strip_user_request_tags(&raw);
                    if !text.is_empty() {
                        if first_user_msg.is_none() {
                            first_user_msg = Some(text.clone());
                        }
                        messages.push(PreviewMessage {
                            is_user: true,
                            text,
                        });
                    }
                }
            }
            Some("PLANNER_RESPONSE") => {
                if let Some(resp) =
                    str_field(&val, "response").or_else(|| str_field(&val, "content"))
                {
                    messages.push(PreviewMessage {
                        is_user: false,
                        text: resp,
                    });
                }
            }
            _ => {}
        }
    }

    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_stem(transcript));

    let title = first_user_msg
        .map(|s| clean_title(&s, 80))
        .unwrap_or_else(|| "(untitled)".to_string());

    if messages.is_empty() && title == "(untitled)" {
        return None;
    }

    Some(Session::new(
        id,
        Tool::Agy,
        title,
        None,
        updated_at.or_else(|| file_mtime(transcript)),
        transcript.to_path_buf(),
        messages,
    ))
}

fn load_omp(home: &Path) -> Vec<Session> {
    let base = home.join(".omp").join("agent").join("sessions");
    if !base.is_dir() {
        return Vec::new();
    }

    let mut sessions = Vec::new();
    for entry in WalkDir::new(&base)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(session) = parse_omp_file(path) {
            sessions.push(session);
        }
    }
    sessions
}

fn parse_omp_file(path: &Path) -> Option<Session> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut explicit_title: Option<String> = None;
    let mut first_user_msg: Option<String> = None;
    let mut messages: Vec<PreviewMessage> = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let is_relevant = line.contains("\"type\":\"session\"")
            || line.contains("\"type\":\"title\"")
            || line.contains("\"type\":\"title_change\"")
            || (line.contains("\"type\":\"message\"")
                && (line.contains("\"role\":\"user\"") || line.contains("\"role\":\"assistant\"")));
        if !is_relevant {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(ts) = str_field(&val, "timestamp").and_then(|s| parse_ts(&s)) {
            update_latest(&mut updated_at, ts);
        }

        match val.get("type").and_then(Value::as_str) {
            Some("session") => {
                if id.is_none() {
                    id = str_field(&val, "id");
                }
                if cwd.is_none() {
                    cwd = str_field(&val, "cwd");
                }
            }
            Some("title" | "title_change") => {
                if let Some(t) = str_field(&val, "title") {
                    explicit_title = Some(t);
                }
            }
            Some("message") => {
                let Some(msg) = val.get("message") else {
                    continue;
                };
                let role = msg.get("role").and_then(Value::as_str);
                if !matches!(role, Some("user" | "assistant")) {
                    continue;
                }
                if let Some(content) = msg.get("content") {
                    let text = extract_text_blocks(content);
                    if !text.is_empty() && !is_boilerplate(&text) {
                        let is_user = role == Some("user");
                        if is_user && first_user_msg.is_none() {
                            first_user_msg = Some(text.clone());
                        }
                        messages.push(PreviewMessage { is_user, text });
                    }
                }
            }
            _ => {}
        }
    }

    let title = explicit_title
        .or(first_user_msg)
        .map(|s| clean_title(&s, 80))
        .unwrap_or_else(|| "(untitled)".to_string());

    if messages.is_empty() && title == "(untitled)" {
        return None;
    }

    Some(Session::new(
        id.unwrap_or_else(|| file_stem(path)),
        Tool::Omp,
        title,
        cwd,
        updated_at.or_else(|| file_mtime(path)),
        path.to_path_buf(),
        messages,
    ))
}

fn str_field(val: &Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn update_latest(slot: &mut Option<DateTime<Utc>>, candidate: DateTime<Utc>) {
    if slot.is_none_or(|cur| candidate > cur) {
        *slot = Some(candidate);
    }
}

fn file_mtime(path: &Path) -> Option<DateTime<Utc>> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()
        .map(DateTime::<Utc>::from)
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string())
}

fn extract_text_blocks(content: &Value) -> String {
    match content {
        Value::String(s) => s.trim().to_string(),
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                let kind = item.get("type").and_then(Value::as_str);
                let is_text = matches!(kind, None | Some("text" | "input_text" | "output_text"));
                if is_text && let Some(t) = item.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                    }
                }
            }
            out.join("\n")
        }
        _ => String::new(),
    }
}

fn is_boilerplate(text: &str) -> bool {
    let t = text.trim_start();
    const PREFIXES: &[&str] = &[
        "<environment_context>",
        "<permissions",
        "<skills_instructions>",
        "<collaboration_mode>",
        "<multi_agent",
        "<system-reminder>",
        "<local-command-",
        "<command-name>",
    ];
    PREFIXES.iter().any(|p| t.starts_with(p))
}

fn strip_user_request_tags(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((_, after_open)) = trimmed.split_once("<USER_REQUEST>") {
        let inner = after_open
            .split_once("</USER_REQUEST>")
            .map_or(after_open, |(body, _)| body);
        return inner.trim().to_string();
    }
    trimmed.to_string()
}

fn clean_title(raw: &str, max_chars: usize) -> String {
    let single_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_agy_user_request_tags() {
        let raw = "<USER_REQUEST>\n  Hello world\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nfoo\n</ADDITIONAL_METADATA>";
        assert_eq!(strip_user_request_tags(raw), "Hello world");
    }

    #[test]
    fn cleans_and_truncates_title() {
        assert_eq!(clean_title("  foo\n\tbar   baz ", 10), "foo bar ba…");
        assert_eq!(clean_title("short", 10), "short");
    }
}
