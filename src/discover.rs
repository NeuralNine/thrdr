use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use serde_json::Value;
use walkdir::WalkDir;

use crate::model::{PreviewMessage, Session, Tool};
use crate::transfer::{self, IMPORTED_META_FILENAME, ImportedSessionRecord};

/// Discover all sessions across every supported tool, sorted newest-first.
pub fn load_all(home: &Path, filter: Option<Tool>, include_subagents: bool) -> Vec<Session> {
    let imported_dir = transfer::default_imported_dir(home);
    load_all_with_imported_dir(home, &imported_dir, filter, include_subagents)
}

/// Discover all native sessions plus imported sessions stored under `imported_dir`.
pub fn load_all_with_imported_dir(
    home: &Path,
    imported_dir: &Path,
    filter: Option<Tool>,
    include_subagents: bool,
) -> Vec<Session> {
    let mut sessions = Vec::new();

    if filter.is_none() || filter == Some(Tool::Claude) {
        sessions.extend(load_claude(home, include_subagents));
    }
    if filter.is_none() || filter == Some(Tool::Codex) {
        sessions.extend(load_codex(home));
    }
    if filter.is_none() || filter == Some(Tool::Agy) {
        sessions.extend(load_agy(home, include_subagents));
    }
    if filter.is_none() || filter == Some(Tool::Omp) {
        sessions.extend(load_omp(home));
    }

    let native_keys: HashSet<(Tool, String)> =
        sessions.iter().map(|s| (s.tool, s.id.clone())).collect();

    for imported in load_imported(imported_dir, filter) {
        if !native_keys.contains(&(imported.tool, imported.id.clone())) {
            sessions.push(imported);
        }
    }

    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    sessions
}

/// Discover only subagent sessions across supported tools (used for lazy toggle in TUI).
pub fn load_subagents(home: &Path) -> Vec<Session> {
    let mut sessions = load_claude_subagents(home);
    sessions.extend(load_agy_subagents(home));
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    sessions
}

fn parse_parallel<T: Send + Sync, F>(items: Vec<T>, parse_fn: F) -> Vec<Session>
where
    F: Fn(&T) -> Option<Session> + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(items.len());
    if workers <= 1 {
        return items.iter().filter_map(parse_fn).collect();
    }

    let next_idx = AtomicUsize::new(0);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let items = &items;
                let next_idx = &next_idx;
                let f = &parse_fn;
                s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= items.len() {
                            break;
                        }
                        if let Some(session) = f(&items[i]) {
                            local.push(session);
                        }
                    }
                    local
                })
            })
            .collect();
        let mut out = Vec::new();
        for h in handles {
            if let Ok(part) = h.join() {
                out.extend(part);
            }
        }
        out
    })
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn load_claude(home: &Path, include_subagents: bool) -> Vec<Session> {
    let base = home.join(".claude").join("projects");
    if !base.is_dir() {
        return Vec::new();
    }

    let mut files: Vec<(PathBuf, Option<String>)> = Vec::new();
    let max_depth = if include_subagents { 4 } else { 2 };
    // Depth 2: ~/.claude/projects/<project>/<session>.jsonl
    // Depth 4: ~/.claude/projects/<project>/<parent_id>/subagents/<agent>.jsonl
    for entry in WalkDir::new(&base)
        .min_depth(2)
        .max_depth(max_depth)
        .into_iter()
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let depth = entry.depth();
        if depth == 2 {
            files.push((path.to_path_buf(), None));
        } else if depth == 4
            && include_subagents
            && path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                == Some("subagents")
        {
            let parent_id = path
                .parent()
                .and_then(Path::parent)
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned());
            files.push((path.to_path_buf(), parent_id));
        }
    }

    // Process largest files first so dynamic work-stealing finishes all cores together.
    files.sort_by_key(|(p, _)| std::cmp::Reverse(file_size(p)));

    parse_parallel(files, |(path, parent_id)| {
        parse_claude_file(path, parent_id.clone())
    })
}

fn load_claude_subagents(home: &Path) -> Vec<Session> {
    let base = home.join(".claude").join("projects");
    if !base.is_dir() {
        return Vec::new();
    }

    let mut files: Vec<(PathBuf, Option<String>)> = Vec::new();
    for entry in WalkDir::new(&base)
        .min_depth(4)
        .max_depth(4)
        .into_iter()
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            != Some("subagents")
        {
            continue;
        }
        let parent_id = path
            .parent()
            .and_then(Path::parent)
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        files.push((path.to_path_buf(), parent_id));
    }

    files.sort_by_key(|(p, _)| std::cmp::Reverse(file_size(p)));

    parse_parallel(files, |(path, parent_id)| {
        parse_claude_file(path, parent_id.clone())
    })
}

fn has_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn parse_claude_file(path: &Path, parent_id: Option<String>) -> Option<Session> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    let mut id: Option<String> = None;
    let mut agent_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut custom_title: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut first_user_msg: Option<String> = None;
    let mut slug: Option<String> = None;
    let mut messages: Vec<PreviewMessage> = Vec::new();

    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }

        // O(1) skip for huge non-chat Claude records (`api-request`, `api-request-blob`,
        // `progress`, `system`, `attachment`, etc.) without UTF-8 validation or JSON parsing.
        if buf.starts_with(b"{\"type\":\"")
            && !buf.starts_with(b"{\"type\":\"user\"")
            && !buf.starts_with(b"{\"type\":\"assistant\"")
            && !buf.starts_with(b"{\"type\":\"custom-title\"")
            && !buf.starts_with(b"{\"type\":\"ai-title\"")
        {
            continue;
        }
        let head = &buf[..buf.len().min(200)];
        if has_bytes(head, b"\"attachment\":{") {
            continue;
        }

        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        if !line.contains("\"type\":\"user\"")
            && !line.contains("\"type\":\"assistant\"")
            && !line.contains("\"type\":\"custom-title\"")
            && !line.contains("\"type\":\"ai-title\"")
        {
            continue;
        }
        if line.contains("\"type\":\"tool_result\"") || line.contains("\"isMeta\":true") {
            continue;
        }
        // Skip assistant records that only contain thinking/tool_use blocks (zero displayable text).
        if line.contains("\"role\":\"assistant\"")
            && line.contains("\"content\":[")
            && !line.contains("\"type\":\"text\"")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        if id.is_none() {
            id = str_field(&val, "sessionId");
        }
        if agent_id.is_none() {
            agent_id = str_field(&val, "agentId");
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

    let session_id = if parent_id.is_some() {
        agent_id.unwrap_or_else(|| file_stem(path))
    } else {
        id.unwrap_or_else(|| file_stem(path))
    };

    Some(
        Session::new(
            session_id,
            Tool::Claude,
            title,
            cwd,
            updated_at.or_else(|| file_mtime(path)),
            path.to_path_buf(),
            messages,
        )
        .with_parent(parent_id),
    )
}

fn load_codex(home: &Path) -> Vec<Session> {
    let codex_dir = home.join(".codex");
    if !codex_dir.is_dir() {
        return Vec::new();
    }

    let titles = load_codex_title_index(&codex_dir.join("session_index.jsonl"));
    let mut files = Vec::new();

    for sub in ["sessions", "archived_sessions"] {
        let dir = codex_dir.join(sub);
        if !dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&dir).into_iter().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                files.push(path.to_path_buf());
            }
        }
    }
    files.sort_by_key(|p| std::cmp::Reverse(file_size(p)));
    parse_parallel(files, |path| parse_codex_file(path, &titles))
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
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    let mut id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut first_user_msg: Option<String> = None;
    let mut messages: Vec<PreviewMessage> = Vec::new();

    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let is_meta = line.contains("\"type\":\"session_meta\"");
        let is_chat = line.contains("\"type\":\"response_item\"")
            && line.contains("\"type\":\"message\"")
            && (line.contains("\"role\":\"user\"") || line.contains("\"role\":\"assistant\""));
        if !is_meta && !is_chat {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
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

fn agy_transcript_entries(home: &Path) -> Vec<(PathBuf, PathBuf)> {
    let roots = [
        home.join(".gemini").join("antigravity-cli").join("brain"),
        home.join(".gemini").join("antigravity").join("brain"),
    ];
    let mut out = Vec::new();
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
            if transcript.is_file() {
                out.push((dir, transcript));
            }
        }
    }
    out
}

fn load_agy(home: &Path, include_subagents: bool) -> Vec<Session> {
    let entries = agy_transcript_entries(home);
    parse_parallel(entries, |(dir, transcript)| {
        parse_agy_file(dir, transcript, include_subagents)
    })
}

fn load_agy_subagents(home: &Path) -> Vec<Session> {
    let entries = agy_transcript_entries(home);
    parse_parallel(entries, |(dir, transcript)| {
        parse_agy_file(dir, transcript, true).filter(Session::is_subagent)
    })
}

fn parse_agy_file(dir: &Path, transcript: &Path, include_subagents: bool) -> Option<Session> {
    let file = File::open(transcript).ok()?;
    let reader = BufReader::new(file);

    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut first_user_msg: Option<String> = None;
    let mut subagent_sender: Option<String> = None;
    let mut subagent_prompt: Option<String> = None;
    let mut messages: Vec<PreviewMessage> = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let want_sys = include_subagents
            && subagent_sender.is_none()
            && line.contains("\"SYSTEM_MESSAGE\"");
        if !want_sys
            && !line.contains("\"USER_INPUT\"")
            && !line.contains("\"PLANNER_RESPONSE\"")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(ts) = str_field(&val, "created_at").and_then(|s| parse_ts(&s)) {
            update_latest(&mut updated_at, ts);
        }

        match val.get("type").and_then(Value::as_str) {
            Some("SYSTEM_MESSAGE") if want_sys => {
                if let Some(raw) = str_field(&val, "content")
                    && let Some((sender, prompt)) = extract_agy_subagent_info(&raw)
                {
                    subagent_sender = Some(sender);
                    subagent_prompt = Some(prompt);
                }
            }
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

    // Subagent conversations have no direct USER_INPUT turns.
    if first_user_msg.is_none() {
        if !include_subagents {
            return None;
        }
        if let Some(prompt) = subagent_prompt.as_deref().filter(|p| !p.is_empty()) {
            messages.insert(
                0,
                PreviewMessage {
                    is_user: true,
                    text: prompt.to_string(),
                },
            );
        }
        if messages.is_empty() {
            return None;
        }
        let title = subagent_prompt
            .filter(|p| !p.is_empty())
            .map(|s| clean_title(&s, 80))
            .unwrap_or_else(|| "(subagent)".to_string());
        let parent_id = Some(subagent_sender.unwrap_or_default());
        return Some(
            Session::new(
                id,
                Tool::Agy,
                title,
                None,
                updated_at.or_else(|| file_mtime(transcript)),
                transcript.to_path_buf(),
                messages,
            )
            .with_parent(parent_id),
        );
    }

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

fn extract_agy_subagent_info(raw: &str) -> Option<(String, String)> {
    let (_, after_sender) = raw.split_once("sender=")?;
    let sender = after_sender.split_whitespace().next()?.trim().to_string();
    if sender.is_empty() {
        return None;
    }
    let prompt = after_sender
        .split_once("content=")
        .map(|(_, rest)| {
            rest.split_once("</SYSTEM_MESSAGE>")
                .map_or(rest, |(body, _)| body)
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    Some((sender, prompt))
}

fn load_omp(home: &Path) -> Vec<Session> {
    let base = home.join(".omp").join("agent").join("sessions");
    if !base.is_dir() {
        return Vec::new();
    }

    let mut files = Vec::new();
    for entry in WalkDir::new(&base)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            files.push(path.to_path_buf());
        }
    }
    parse_parallel(files, |path| parse_omp_file(path))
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

fn load_imported(imported_dir: &Path, filter: Option<Tool>) -> Vec<Session> {
    if !imported_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(imported_dir) else {
        return Vec::new();
    };
    let dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    parse_parallel(dirs, |dir| parse_imported_dir(dir, filter))
}

fn parse_imported_dir(dir: &Path, filter: Option<Tool>) -> Option<Session> {
    let meta_path = dir.join(IMPORTED_META_FILENAME);
    let raw_meta = fs::read_to_string(&meta_path).ok()?;
    let record: ImportedSessionRecord = serde_json::from_str(&raw_meta).ok()?;

    if filter.is_some_and(|t| t != record.tool) {
        return None;
    }

    let raw_path = dir.join(&record.raw_filename);
    let transcript_path = dir.join(&record.transcript_filename);

    let parsed = if raw_path.is_file() {
        match record.tool {
            Tool::Claude => parse_claude_file(&raw_path, None),
            Tool::Codex => parse_codex_file(&raw_path, &HashMap::new()),
            Tool::Agy => parse_agy_file(dir, &raw_path, true),
            Tool::Omp => parse_omp_file(&raw_path),
        }
    } else {
        None
    };

    let (parsed_title, parsed_cwd, parsed_ts, mut messages) = match parsed {
        Some(s) => (Some(s.original_title), s.cwd, s.updated_at, s.messages),
        None => (None, None, None, Vec::new()),
    };

    if messages.is_empty() && transcript_path.is_file() {
        messages = parse_markdown_transcript(&transcript_path);
    }

    let title = if !record.original_title.trim().is_empty() {
        record.original_title
    } else if !record.title.trim().is_empty() {
        record.title
    } else {
        parsed_title.unwrap_or_else(|| "(untitled)".to_string())
    };

    let cwd = record.cwd.or(parsed_cwd);
    let updated_at = record
        .updated_at
        .as_deref()
        .and_then(parse_ts)
        .or(parsed_ts)
        .or_else(|| file_mtime(&raw_path))
        .or_else(|| file_mtime(&transcript_path));

    let session_path = if raw_path.is_file() {
        raw_path
    } else {
        transcript_path.clone()
    };

    Some(
        Session::new(
            record.id,
            record.tool,
            title,
            cwd,
            updated_at,
            session_path,
            messages,
        )
        .with_imported_transcript(Some(transcript_path)),
    )
}

fn parse_markdown_transcript(path: &Path) -> Vec<PreviewMessage> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    let mut current_role: Option<bool> = None;
    let mut buf = String::new();

    for line in content.lines() {
        if line == "## User" || line == "## Assistant" {
            if let Some(is_user) = current_role.take() {
                let text = buf.trim().to_string();
                if !text.is_empty() {
                    messages.push(PreviewMessage { is_user, text });
                }
            }
            buf.clear();
            current_role = Some(line == "## User");
            continue;
        }
        if current_role.is_some() {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        }
    }
    if let Some(is_user) = current_role {
        let text = buf.trim().to_string();
        if !text.is_empty() {
            messages.push(PreviewMessage { is_user, text });
        }
    }
    messages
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
    fn extracts_agy_subagent_sender_and_prompt() {
        let raw = "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-11T02:06:15Z sender=parent-uuid-1 priority=HIGH content=Generate a logo\n</SYSTEM_MESSAGE>";
        let (sender, prompt) = extract_agy_subagent_info(raw).unwrap();
        assert_eq!(sender, "parent-uuid-1");
        assert_eq!(prompt, "Generate a logo");
    }

    #[test]
    fn cleans_and_truncates_title() {
        assert_eq!(clean_title("  foo\n\tbar   baz ", 10), "foo bar ba…");
        assert_eq!(clean_title("short", 10), "short");
    }
}
