use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Datelike, SecondsFormat, Timelike, Utc};
use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::{Deserialize, Serialize};

use crate::meta::{MetaStore, TagColor, normalize_group, normalize_tag};
use crate::model::{Session, Tool};

pub const MANIFEST_VERSION: u32 = 1;
pub const MANIFEST_FILENAME: &str = "manifest.json";
pub const IMPORTED_META_FILENAME: &str = "imported.json";
pub const TRANSCRIPT_MD_FILENAME: &str = "transcript.md";

const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;
const ZIP_FLAG_UTF8: u16 = 0x0800;
const ZIP_FLAG_ENCRYPTED: u16 = 0x0001;
const ZIP_VERSION_NEEDED: u16 = 20;
const ZIP_VERSION_MADE_BY_UNIX: u16 = (3 << 8) | 20;
const ZIP_UNIX_FILE_ATTR: u32 = 0o100644 << 16;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    Native,
    ArchiveOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportManifest {
    pub version: u32,
    pub exported_at: String,
    #[serde(default)]
    pub tags: BTreeMap<String, TagColor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default)]
    pub sessions: Vec<ExportedSession>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedSession {
    pub id: String,
    pub tool: Tool,
    pub title: String,
    pub original_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub starred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub raw_file: String,
    pub transcript_file: String,
    pub source_filename: String,
}

/// Sidecar metadata written inside `~/.local/share/thrdr/imported/<tool>_<safe_id>/imported.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedSessionRecord {
    pub id: String,
    pub tool: Tool,
    pub title: String,
    pub original_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub raw_filename: String,
    pub transcript_filename: String,
}

#[derive(Debug, Clone)]
pub struct ExportSummary {
    pub path: PathBuf,
    pub session_count: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ImportSummary {
    pub imported_native: usize,
    pub imported_handoff: usize,
    pub skipped_existing: usize,
    pub tags_merged: usize,
    pub aliases_merged: usize,
}

impl ImportSummary {
    pub fn total_imported(&self) -> usize {
        self.imported_native + self.imported_handoff
    }
}

/// Expand a leading `~` or `~/` using `home`.
pub fn expand_tilde_str(raw: &str, home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// Expand a leading `~` or `~/` on a `Path` using `home`.
pub fn expand_tilde_path(path: &Path, home: &Path) -> PathBuf {
    match path.to_str() {
        Some(s) => expand_tilde_str(s, home),
        None => path.to_path_buf(),
    }
}

/// Imported sessions root derived from `meta_path` (matches `~/.local/share/thrdr/imported/`).
pub fn imported_dir_from_meta(meta_path: &Path, home: &Path) -> PathBuf {
    meta_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("imported"))
        .unwrap_or_else(|| default_imported_dir(home))
}

/// Base local data directory for `thrdr` derived from `meta_path` (matches `<data_local_dir>/thrdr`).
pub fn data_dir_from_meta(meta_path: &Path, home: &Path) -> PathBuf {
    meta_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            dirs::data_local_dir()
                .map(|d| d.join("thrdr"))
                .unwrap_or_else(|| home.join(".thrdr"))
        })
}

/// Write a clean Markdown transcript for cross-harness handoff to
/// `<base_dir>/handoffs/<source_tool>_<safe_id>.md` via atomic temp + rename.
/// Creates parent directories automatically and NEVER writes into agent harness directories.
pub fn write_handoff_transcript(session: &Session, base_dir: &Path) -> io::Result<PathBuf> {
    let filename = format!("{}_{}.md", session.tool, safe_id(&session.id));
    let dest = base_dir.join("handoffs").join(filename);
    let md = if session.messages.is_empty()
        && let Some(md_path) = &session.imported_transcript
        && let Ok(existing) = fs::read_to_string(md_path)
    {
        existing
    } else {
        render_transcript_markdown(session)
    };
    write_atomic(&dest, md.as_bytes())?;
    Ok(dest)
}

/// Default imported sessions root matching `MetaStore::default_path().parent()`.
/// When `home` differs from the process user's home (e.g. isolated tests), stays strictly under `home`.
pub fn default_imported_dir(home: &Path) -> PathBuf {
    if dirs::home_dir().as_deref() == Some(home)
        && let Some(meta_dir) =
            MetaStore::default_path().and_then(|p| p.parent().map(Path::to_path_buf))
    {
        return meta_dir.join("imported");
    }
    let xdg = home
        .join(".local")
        .join("share")
        .join("thrdr")
        .join("imported");
    if xdg.is_dir() {
        return xdg;
    }
    let dot = home.join(".thrdr").join("imported");
    if dot.is_dir() {
        return dot;
    }
    xdg
}

/// Format byte sizes compactly for CLI/TUI summaries (`12.4 KB`, `3.1 MB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Encode a project cwd identically to Claude Code's `~/.claude/projects/<encoded>/`.
/// Every non-ASCII-alphanumeric character (`/`, `.`, `_`, `-`, spaces, etc.) becomes `-`.
pub fn encode_claude_project_dir(cwd: &str) -> String {
    let trimmed = if cwd == "/" {
        "/"
    } else {
        cwd.trim_end_matches(['/', '\\'])
    };
    if trimmed.is_empty() {
        return "-".to_string();
    }
    trimmed
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Encode a project cwd identically to omp's `~/.omp/agent/sessions/<encoded>/`.
/// Paths inside `home` strip the `home` prefix (`home` itself becomes `-`); path separators become `-`.
pub fn encode_omp_session_dir(cwd: &str, home: &Path) -> String {
    let home_str = home.to_string_lossy();
    let home_trimmed = home_str.trim_end_matches(['/', '\\']);
    let cwd_trimmed = if cwd == "/" {
        "/"
    } else {
        cwd.trim_end_matches(['/', '\\'])
    };

    let rel = if !home_trimmed.is_empty() && cwd_trimmed == home_trimmed {
        ""
    } else if !home_trimmed.is_empty()
        && let Some(rest) = cwd_trimmed.strip_prefix(home_trimmed)
        && (rest.starts_with('/') || rest.starts_with('\\'))
    {
        rest
    } else {
        cwd_trimmed
    };

    if rel.is_empty() {
        return "-".to_string();
    }

    let encoded: String = rel
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();

    if encoded.starts_with('-') {
        encoded
    } else {
        format!("-{encoded}")
    }
}

/// Sanitize a session ID into a safe single path component (preserves UUIDs and hyphens).
pub fn safe_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for c in id.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    while out.contains("..") {
        out = out.replace("..", "__");
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Sanitize a raw filename into a safe single filename component.
fn safe_filename(raw: &str, fallback: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let mut out = String::with_capacity(base.len());
    for c in base.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    while out.contains("..") {
        out = out.replace("..", "__");
    }
    let trimmed = out.trim_start_matches('.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn ensure_jsonl_ext(name: String) -> String {
    if name.ends_with(".jsonl") {
        name
    } else {
        format!("{name}.jsonl")
    }
}

/// Render a clean, portable Markdown transcript for human reading and LLM handoff.
pub fn render_transcript_markdown(session: &Session) -> String {
    let mut md = String::new();
    md.push_str(&format!("# {}\n\n", session.title));
    md.push_str(&format!("- **Tool:** {}\n", session.tool));
    md.push_str(&format!("- **Session ID:** `{}`\n", session.id));
    if let Some(cwd) = &session.cwd {
        md.push_str(&format!("- **Directory:** `{cwd}`\n"));
    }
    if let Some(dt) = session.updated_at {
        md.push_str(&format!(
            "- **Updated:** {}\n",
            dt.to_rfc3339_opts(SecondsFormat::Secs, true)
        ));
    }
    if !session.tags.is_empty() {
        let tags: Vec<String> = session.tags.iter().map(|t| format!("#{t}")).collect();
        md.push_str(&format!("- **Tags:** {}\n", tags.join(", ")));
    }
    md.push_str("\n---\n\n");

    if session.messages.is_empty() {
        md.push_str("*(No text messages recorded)*\n");
        return md;
    }

    for (i, msg) in session.messages.iter().enumerate() {
        if i > 0 {
            md.push('\n');
        }
        if msg.is_user {
            md.push_str("## User\n\n");
        } else {
            md.push_str("## Assistant\n\n");
        }
        md.push_str(msg.text.trim_end());
        md.push('\n');
    }

    md
}

/// Export selected sessions into a portable `.zip` archive (manifest + verbatim raw logs + markdown transcripts).
pub fn export_sessions(
    sessions: &[&Session],
    meta: &MetaStore,
    dest_zip: &Path,
) -> io::Result<ExportSummary> {
    let dest = match dirs::home_dir() {
        Some(home) => expand_tilde_path(dest_zip, &home),
        None => dest_zip.to_path_buf(),
    };

    let now = Utc::now();
    let mut zip = ZipWriter::new(now);
    let mut manifest_tags: BTreeMap<String, TagColor> = BTreeMap::new();
    let mut manifest_groups: Vec<String> = Vec::new();
    let mut exported_sessions: Vec<ExportedSession> = Vec::with_capacity(sessions.len());
    let mut used_folders: HashSet<(Tool, String)> = HashSet::new();

    for session in sessions {
        let raw_bytes = fs::read(&session.path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "read session {} ({}): {e}",
                    session.id,
                    session.path.display()
                ),
            )
        })?;

        let base_folder = safe_id(&session.id);
        let mut folder = base_folder.clone();
        let mut suffix = 2usize;
        while !used_folders.insert((session.tool, folder.clone())) {
            folder = format!("{base_folder}_{suffix}");
            suffix += 1;
        }

        let source_filename = session
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| safe_filename(n, "session.jsonl"))
            .unwrap_or_else(|| "session.jsonl".to_string());

        let raw_file = format!("sessions/{}/{}/{}", session.tool, folder, source_filename);
        let transcript_file = format!(
            "sessions/{}/{}/{}",
            session.tool, folder, TRANSCRIPT_MD_FILENAME
        );

        let transcript_md = if session.messages.is_empty()
            && let Some(md_path) = &session.imported_transcript
            && let Ok(existing) = fs::read_to_string(md_path)
        {
            existing
        } else {
            render_transcript_markdown(session)
        };

        zip.add_file(&raw_file, &raw_bytes)?;
        zip.add_file(&transcript_file, transcript_md.as_bytes())?;

        let key = session.storage_key();
        let alias = meta
            .sessions
            .get(&key)
            .and_then(|m| m.alias.clone())
            .or_else(|| session.is_renamed().then(|| session.title.clone()));

        let mut tags = session.tags.clone();
        if let Some(m) = meta.sessions.get(&key) {
            for t in &m.tags {
                if !tags.contains(t) {
                    tags.push(t.clone());
                }
            }
        }
        tags.sort();
        for t in &tags {
            manifest_tags
                .entry(t.clone())
                .or_insert_with(|| meta.tag_color(t));
        }

        let group = meta
            .sessions
            .get(&key)
            .and_then(|m| m.group.clone())
            .or_else(|| session.group.clone());
        if let Some(g) = &group
            && !manifest_groups.iter().any(|x| x.eq_ignore_ascii_case(g))
        {
            manifest_groups.push(g.clone());
        }

        let starred =
            meta.sessions.get(&key).map(|m| m.starred).unwrap_or(false) || session.starred;

        let updated_at = session
            .updated_at
            .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true));

        exported_sessions.push(ExportedSession {
            id: session.id.clone(),
            tool: session.tool,
            title: session.title.clone(),
            original_title: session.original_title.clone(),
            alias,
            tags,
            group,
            starred,
            cwd: session.cwd.clone(),
            updated_at,
            raw_file,
            transcript_file,
            source_filename,
        });
    }

    let manifest = ExportManifest {
        version: MANIFEST_VERSION,
        exported_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        tags: manifest_tags,
        groups: manifest_groups,
        sessions: exported_sessions,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| io::Error::other(format!("serialize manifest: {e}")))?;
    zip.add_file(MANIFEST_FILENAME, &manifest_json)?;

    let archive_bytes = zip.finish()?;
    let bytes = archive_bytes.len() as u64;
    write_atomic(&dest, &archive_bytes)?;

    Ok(ExportSummary {
        path: dest,
        session_count: sessions.len(),
        bytes,
    })
}

/// Import a `thrdr` `.zip` archive in either `Native` or `ArchiveOnly` mode.
/// Never overwrites existing files and NEVER writes into `~/.gemini/`.
pub fn import_archive(
    zip_path: &Path,
    home: &Path,
    meta: &mut MetaStore,
    meta_path: &Path,
    mode: ImportMode,
    remap_dir: Option<&Path>,
) -> io::Result<ImportSummary> {
    let resolved_zip = expand_tilde_path(zip_path, home);
    let entries = read_zip(&resolved_zip)?;

    let manifest_bytes = entries.get(MANIFEST_FILENAME).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("archive is missing {MANIFEST_FILENAME}"),
        )
    })?;
    let manifest: ExportManifest = serde_json::from_slice(manifest_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {MANIFEST_FILENAME}: {e}"),
        )
    })?;
    if manifest.version != MANIFEST_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported manifest version: {}", manifest.version),
        ));
    }

    let imported_root = imported_dir_from_meta(meta_path, home);
    let mut summary = ImportSummary::default();

    // Merge global tag color registry without overwriting existing colors.
    for (raw_name, color) in &manifest.tags {
        if let Some(name) = normalize_tag(raw_name) {
            meta.tags.entry(name).or_insert(*color);
        }
    }
    for raw_group in &manifest.groups {
        meta.ensure_group(raw_group);
    }

    for entry in &manifest.sessions {
        validate_zip_entry_name(&entry.raw_file)?;
        validate_zip_entry_name(&entry.transcript_file)?;

        let raw_bytes = entries.get(&entry.raw_file).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("archive is missing raw session file {}", entry.raw_file),
            )
        })?;
        let transcript_bytes = entries.get(&entry.transcript_file).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("archive is missing transcript {}", entry.transcript_file),
            )
        })?;

        let outcome = match (mode, entry.tool) {
            // `agy` never writes into ~/.gemini/; always store as an imported handoff session.
            (ImportMode::ArchiveOnly, _) | (ImportMode::Native, Tool::Agy) => import_as_handoff(
                entry,
                raw_bytes,
                transcript_bytes,
                &imported_root,
                remap_dir,
            )?,
            (ImportMode::Native, Tool::Claude) => {
                import_claude_native(entry, raw_bytes, home, remap_dir)?
            }
            (ImportMode::Native, Tool::Codex) => import_codex_native(entry, raw_bytes, home)?,
            (ImportMode::Native, Tool::Omp) => {
                import_omp_native(entry, raw_bytes, home, remap_dir)?
            }
        };

        match outcome {
            WriteOutcome::Native => summary.imported_native += 1,
            WriteOutcome::Handoff => summary.imported_handoff += 1,
            WriteOutcome::SkippedExisting => summary.skipped_existing += 1,
        }

        merge_session_meta(entry, &manifest.tags, meta, &mut summary);
    }

    meta.save(meta_path)?;
    Ok(summary)
}

enum WriteOutcome {
    Native,
    Handoff,
    SkippedExisting,
}

fn effective_cwd_string(entry: &ExportedSession, home: &Path, remap_dir: Option<&Path>) -> String {
    if let Some(dir) = remap_dir {
        return dir.to_string_lossy().into_owned();
    }
    if let Some(cwd) = &entry.cwd
        && !cwd.trim().is_empty()
    {
        return cwd.clone();
    }
    home.to_string_lossy().into_owned()
}

fn import_claude_native(
    entry: &ExportedSession,
    raw_bytes: &[u8],
    home: &Path,
    remap_dir: Option<&Path>,
) -> io::Result<WriteOutcome> {
    let cwd = effective_cwd_string(entry, home, remap_dir);
    let encoded = encode_claude_project_dir(&cwd);
    let filename = format!("{}.jsonl", safe_id(&entry.id));
    let dest = home
        .join(".claude")
        .join("projects")
        .join(encoded)
        .join(filename);
    if dest.exists() {
        return Ok(WriteOutcome::SkippedExisting);
    }
    write_atomic(&dest, raw_bytes)?;
    Ok(WriteOutcome::Native)
}

fn import_codex_native(
    entry: &ExportedSession,
    raw_bytes: &[u8],
    home: &Path,
) -> io::Result<WriteOutcome> {
    let (year, month, day) = codex_date_parts(entry);
    let fallback = format!("{}.jsonl", safe_id(&entry.id));
    let filename = ensure_jsonl_ext(safe_filename(&entry.source_filename, &fallback));
    let dest = home
        .join(".codex")
        .join("sessions")
        .join(year)
        .join(month)
        .join(day)
        .join(filename);
    if dest.exists() {
        return Ok(WriteOutcome::SkippedExisting);
    }
    write_atomic(&dest, raw_bytes)?;
    Ok(WriteOutcome::Native)
}

fn codex_date_parts(entry: &ExportedSession) -> (String, String, String) {
    if let Some(ts) = &entry.updated_at
        && let Ok(dt) = DateTime::parse_from_rfc3339(ts)
    {
        let utc = dt.with_timezone(&Utc);
        return (
            format!("{:04}", utc.year()),
            format!("{:02}", utc.month()),
            format!("{:02}", utc.day()),
        );
    }
    if let Some(rest) = entry.source_filename.strip_prefix("rollout-")
        && rest.len() >= 10
    {
        let bytes = rest.as_bytes();
        if bytes[4] == b'-'
            && bytes[7] == b'-'
            && rest[0..4].bytes().all(|b| b.is_ascii_digit())
            && rest[5..7].bytes().all(|b| b.is_ascii_digit())
            && rest[8..10].bytes().all(|b| b.is_ascii_digit())
        {
            return (
                rest[0..4].to_string(),
                rest[5..7].to_string(),
                rest[8..10].to_string(),
            );
        }
    }
    let now = Utc::now();
    (
        format!("{:04}", now.year()),
        format!("{:02}", now.month()),
        format!("{:02}", now.day()),
    )
}

fn import_omp_native(
    entry: &ExportedSession,
    raw_bytes: &[u8],
    home: &Path,
    remap_dir: Option<&Path>,
) -> io::Result<WriteOutcome> {
    let cwd = effective_cwd_string(entry, home, remap_dir);
    let encoded = encode_omp_session_dir(&cwd, home);
    let fallback = format!("{}.jsonl", safe_id(&entry.id));
    let filename = ensure_jsonl_ext(safe_filename(&entry.source_filename, &fallback));
    let dest = home
        .join(".omp")
        .join("agent")
        .join("sessions")
        .join(encoded)
        .join(filename);
    if dest.exists() {
        return Ok(WriteOutcome::SkippedExisting);
    }
    write_atomic(&dest, raw_bytes)?;
    Ok(WriteOutcome::Native)
}

fn import_as_handoff(
    entry: &ExportedSession,
    raw_bytes: &[u8],
    transcript_bytes: &[u8],
    imported_root: &Path,
    remap_dir: Option<&Path>,
) -> io::Result<WriteOutcome> {
    let dir_name = format!("{}_{}", entry.tool, safe_id(&entry.id));
    let dest_dir = imported_root.join(dir_name);
    let meta_file = dest_dir.join(IMPORTED_META_FILENAME);
    if meta_file.exists() {
        return Ok(WriteOutcome::SkippedExisting);
    }

    fs::create_dir_all(&dest_dir)?;

    let raw_filename = if entry.tool == Tool::Agy {
        "transcript.jsonl".to_string()
    } else {
        let fallback = format!("{}.jsonl", safe_id(&entry.id));
        safe_filename(&entry.source_filename, &fallback)
    };

    let cwd = remap_dir
        .map(|d| d.to_string_lossy().into_owned())
        .or_else(|| entry.cwd.clone());

    let record = ImportedSessionRecord {
        id: entry.id.clone(),
        tool: entry.tool,
        title: entry.title.clone(),
        original_title: entry.original_title.clone(),
        cwd,
        updated_at: entry.updated_at.clone(),
        raw_filename: raw_filename.clone(),
        transcript_filename: TRANSCRIPT_MD_FILENAME.to_string(),
    };
    let record_json = serde_json::to_vec_pretty(&record)
        .map_err(|e| io::Error::other(format!("serialize imported record: {e}")))?;

    write_atomic(&dest_dir.join(&raw_filename), raw_bytes)?;
    write_atomic(&dest_dir.join(TRANSCRIPT_MD_FILENAME), transcript_bytes)?;
    write_atomic(&meta_file, &record_json)?;

    Ok(WriteOutcome::Handoff)
}

fn merge_session_meta(
    entry: &ExportedSession,
    manifest_tags: &BTreeMap<String, TagColor>,
    meta: &mut MetaStore,
    summary: &mut ImportSummary,
) {
    let cleaned_alias = entry
        .alias
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != entry.original_title)
        .map(ToOwned::to_owned);

    let normalized_tags: Vec<String> = entry.tags.iter().filter_map(|t| normalize_tag(t)).collect();

    let normalized_group = entry.group.as_deref().and_then(normalize_group);

    if cleaned_alias.is_none()
        && normalized_tags.is_empty()
        && normalized_group.is_none()
        && !entry.starred
    {
        return;
    }

    let canonical_group = normalized_group.and_then(|g| meta.ensure_group(&g));

    let key = format!("{}:{}", entry.tool, entry.id);
    let sess_meta = meta.sessions.entry(key).or_default();

    if entry.starred {
        sess_meta.starred = true;
    }
    if let Some(group) = canonical_group
        && sess_meta.group.is_none()
    {
        sess_meta.group = Some(group);
    }

    if let Some(alias) = cleaned_alias
        && sess_meta.alias.is_none()
    {
        sess_meta.alias = Some(alias);
        summary.aliases_merged += 1;
    }

    for tag in normalized_tags {
        let fallback_color = manifest_tags.get(&tag).copied().unwrap_or(TagColor::Cyan);
        meta.tags.entry(tag.clone()).or_insert(fallback_color);
        if !sess_meta.tags.contains(&tag) {
            sess_meta.tags.push(tag);
            summary.tags_merged += 1;
        }
    }
    sess_meta.tags.sort();
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("thrdr.tmp");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    if let Err(err) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal, standards-compliant PKZIP writer (Deflate) & reader (Stored/Deflate)
// ---------------------------------------------------------------------------

struct ZipCentralEntry {
    name: Vec<u8>,
    crc32: u32,
    comp_size: u32,
    uncomp_size: u32,
    local_offset: u32,
}

struct ZipWriter {
    buf: Vec<u8>,
    entries: Vec<ZipCentralEntry>,
    dos_time: u16,
    dos_date: u16,
}

impl ZipWriter {
    fn new(timestamp: DateTime<Utc>) -> Self {
        let (dos_time, dos_date) = to_dos_datetime(timestamp);
        Self {
            buf: Vec::new(),
            entries: Vec::new(),
            dos_time,
            dos_date,
        }
    }

    fn add_file(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        validate_zip_entry_name(name)?;
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "ZIP entry name exceeds 64 KiB")
        })?;
        let uncomp_size = u32::try_from(data.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "ZIP entry exceeds 4 GiB standard ZIP limit",
            )
        })?;
        let local_offset = u32::try_from(self.buf.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "ZIP archive exceeds 4 GiB standard ZIP limit",
            )
        })?;

        let crc32 = crc32fast::hash(data);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data)?;
        let compressed = encoder.finish()?;
        let comp_size = u32::try_from(compressed.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "compressed ZIP entry exceeds 4 GiB limit",
            )
        })?;

        // Local File Header
        push_u32(&mut self.buf, ZIP_LOCAL_HEADER_SIG);
        push_u16(&mut self.buf, ZIP_VERSION_NEEDED);
        push_u16(&mut self.buf, ZIP_FLAG_UTF8);
        push_u16(&mut self.buf, ZIP_METHOD_DEFLATE);
        push_u16(&mut self.buf, self.dos_time);
        push_u16(&mut self.buf, self.dos_date);
        push_u32(&mut self.buf, crc32);
        push_u32(&mut self.buf, comp_size);
        push_u32(&mut self.buf, uncomp_size);
        push_u16(&mut self.buf, name_len);
        push_u16(&mut self.buf, 0); // extra len
        self.buf.extend_from_slice(name_bytes);
        self.buf.extend_from_slice(&compressed);

        self.entries.push(ZipCentralEntry {
            name: name_bytes.to_vec(),
            crc32,
            comp_size,
            uncomp_size,
            local_offset,
        });
        Ok(())
    }

    fn finish(mut self) -> io::Result<Vec<u8>> {
        let entry_count = u16::try_from(self.entries.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "ZIP archive exceeds 65535 entry limit",
            )
        })?;
        let cd_offset = u32::try_from(self.buf.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "ZIP archive exceeds 4 GiB standard ZIP limit",
            )
        })?;

        for entry in &self.entries {
            let name_len = entry.name.len() as u16;
            push_u32(&mut self.buf, ZIP_CENTRAL_HEADER_SIG);
            push_u16(&mut self.buf, ZIP_VERSION_MADE_BY_UNIX);
            push_u16(&mut self.buf, ZIP_VERSION_NEEDED);
            push_u16(&mut self.buf, ZIP_FLAG_UTF8);
            push_u16(&mut self.buf, ZIP_METHOD_DEFLATE);
            push_u16(&mut self.buf, self.dos_time);
            push_u16(&mut self.buf, self.dos_date);
            push_u32(&mut self.buf, entry.crc32);
            push_u32(&mut self.buf, entry.comp_size);
            push_u32(&mut self.buf, entry.uncomp_size);
            push_u16(&mut self.buf, name_len);
            push_u16(&mut self.buf, 0); // extra len
            push_u16(&mut self.buf, 0); // comment len
            push_u16(&mut self.buf, 0); // disk number start
            push_u16(&mut self.buf, 0); // internal attrs
            push_u32(&mut self.buf, ZIP_UNIX_FILE_ATTR);
            push_u32(&mut self.buf, entry.local_offset);
            self.buf.extend_from_slice(&entry.name);
        }

        let cd_size = u32::try_from(self.buf.len() - cd_offset as usize).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "ZIP central directory exceeds 4 GiB limit",
            )
        })?;

        // End of Central Directory Record (EOCD)
        push_u32(&mut self.buf, ZIP_EOCD_SIG);
        push_u16(&mut self.buf, 0); // disk number
        push_u16(&mut self.buf, 0); // disk with central dir
        push_u16(&mut self.buf, entry_count);
        push_u16(&mut self.buf, entry_count);
        push_u32(&mut self.buf, cd_size);
        push_u32(&mut self.buf, cd_offset);
        push_u16(&mut self.buf, 0); // comment length

        Ok(self.buf)
    }
}

fn to_dos_datetime(dt: DateTime<Utc>) -> (u16, u16) {
    let year = dt.year().clamp(1980, 2107) as u16 - 1980;
    let month = dt.month() as u16;
    let day = dt.day() as u16;
    let hour = dt.hour() as u16;
    let minute = dt.minute() as u16;
    let sec2 = (dt.second() / 2) as u16;
    let dos_time = (hour << 11) | (minute << 5) | sec2;
    let dos_date = (year << 9) | (month << 5) | day;
    (dos_time, dos_date)
}

pub fn validate_zip_entry_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid empty or NUL ZIP entry path",
        ));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsafe absolute ZIP entry path: {name}"),
        ));
    }
    if name.as_bytes().get(1) == Some(&b':') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsafe drive-prefixed ZIP entry path: {name}"),
        ));
    }
    for segment in name.split(['/', '\\']) {
        if segment == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsafe path traversal in ZIP entry: {name}"),
            ));
        }
    }
    Ok(())
}

pub fn read_zip(path: &Path) -> io::Result<BTreeMap<String, Vec<u8>>> {
    let data = fs::read(path)?;
    read_zip_bytes(&data)
}

pub fn read_zip_bytes(data: &[u8]) -> io::Result<BTreeMap<String, Vec<u8>>> {
    if data.len() < 22 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a valid ZIP archive (file too small)",
        ));
    }

    let min_eocd = data.len().saturating_sub(22 + u16::MAX as usize);
    let mut eocd_pos = None;
    for pos in (min_eocd..=data.len() - 22).rev() {
        if read_u32(data, pos)? == ZIP_EOCD_SIG {
            let comment_len = read_u16(data, pos + 20)? as usize;
            if pos + 22 + comment_len == data.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }

    let eocd_pos = eocd_pos.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "not a valid ZIP archive (missing end of central directory)",
        )
    })?;

    let total_entries = read_u16(data, eocd_pos + 10)? as usize;
    let cd_size = read_u32(data, eocd_pos + 12)? as usize;
    let cd_offset = read_u32(data, eocd_pos + 16)? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= eocd_pos)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupted ZIP central directory bounds",
            )
        })?;

    let mut out = BTreeMap::new();
    let mut cursor = cd_offset;

    for _ in 0..total_entries {
        if cursor + 46 > cd_end || read_u32(data, cursor)? != ZIP_CENTRAL_HEADER_SIG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupted ZIP central directory header",
            ));
        }

        let flags = read_u16(data, cursor + 8)?;
        if flags & ZIP_FLAG_ENCRYPTED != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encrypted ZIP archives are not supported",
            ));
        }
        let method = read_u16(data, cursor + 10)?;
        let expected_crc = read_u32(data, cursor + 16)?;
        let comp_size = read_u32(data, cursor + 20)? as usize;
        let uncomp_size = read_u32(data, cursor + 24)? as usize;
        let name_len = read_u16(data, cursor + 28)? as usize;
        let extra_len = read_u16(data, cursor + 30)? as usize;
        let comment_len = read_u16(data, cursor + 32)? as usize;
        let local_offset = read_u32(data, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|&end| end <= cd_end)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "truncated ZIP entry name")
            })?;
        let name = std::str::from_utf8(&data[name_start..name_end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 ZIP entry name"))?
            .to_string();

        validate_zip_entry_name(&name)?;

        cursor = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .filter(|&end| end <= cd_end)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated ZIP central directory record",
                )
            })?;

        // Standard directory entries end with '/' and have no payload.
        if name.ends_with('/') {
            continue;
        }

        if local_offset + 30 > cd_offset || read_u32(data, local_offset)? != ZIP_LOCAL_HEADER_SIG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupted ZIP local header for {name}"),
            ));
        }
        let local_name_len = read_u16(data, local_offset + 26)? as usize;
        let local_extra_len = read_u16(data, local_offset + 28)? as usize;
        let data_start = local_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(local_name_len))
            .and_then(|v| v.checked_add(local_extra_len))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "ZIP offset overflow"))?;
        let data_end = data_start
            .checked_add(comp_size)
            .filter(|&end| end <= cd_offset)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("truncated ZIP entry data for {name}"),
                )
            })?;
        let comp_slice = &data[data_start..data_end];

        let uncompressed = match method {
            ZIP_METHOD_STORED => comp_slice.to_vec(),
            ZIP_METHOD_DEFLATE => {
                let mut decoder = DeflateDecoder::new(comp_slice);
                let mut buf = Vec::with_capacity(uncomp_size.min(16 * 1024 * 1024));
                decoder.read_to_end(&mut buf)?;
                buf
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported ZIP compression method {other} for {name}"),
                ));
            }
        };

        if uncompressed.len() != uncomp_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "size mismatch for {name}: expected {uncomp_size}, got {}",
                    uncompressed.len()
                ),
            ));
        }
        let actual_crc = crc32fast::hash(&uncompressed);
        if actual_crc != expected_crc {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "CRC32 mismatch for {name}: expected {expected_crc:#010x}, got {actual_crc:#010x}"
                ),
            ));
        }

        out.insert(name, uncompressed);
    }

    Ok(out)
}

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn read_u16(data: &[u8], offset: usize) -> io::Result<u16> {
    let bytes: [u8; 2] = data
        .get(offset..offset + 2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF in ZIP"))?
        .try_into()
        .unwrap();
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(data: &[u8], offset: usize) -> io::Result<u32> {
    let bytes: [u8; 4] = data
        .get(offset..offset + 4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF in ZIP"))?
        .try_into()
        .unwrap();
    Ok(u32::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover;
    use crate::model::PreviewMessage;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "thrdr-transfer-test-{}-{}-{seq}",
                label,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut central = Vec::new();
        for &(name, content) in entries {
            let local_offset = buf.len() as u32;
            let crc = crc32fast::hash(content);
            let size = content.len() as u32;
            let name_bytes = name.as_bytes();
            let name_len = name_bytes.len() as u16;

            push_u32(&mut buf, ZIP_LOCAL_HEADER_SIG);
            push_u16(&mut buf, ZIP_VERSION_NEEDED);
            push_u16(&mut buf, ZIP_FLAG_UTF8);
            push_u16(&mut buf, ZIP_METHOD_STORED);
            push_u16(&mut buf, 0);
            push_u16(&mut buf, 0);
            push_u32(&mut buf, crc);
            push_u32(&mut buf, size);
            push_u32(&mut buf, size);
            push_u16(&mut buf, name_len);
            push_u16(&mut buf, 0);
            buf.extend_from_slice(name_bytes);
            buf.extend_from_slice(content);

            push_u32(&mut central, ZIP_CENTRAL_HEADER_SIG);
            push_u16(&mut central, ZIP_VERSION_MADE_BY_UNIX);
            push_u16(&mut central, ZIP_VERSION_NEEDED);
            push_u16(&mut central, ZIP_FLAG_UTF8);
            push_u16(&mut central, ZIP_METHOD_STORED);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, crc);
            push_u32(&mut central, size);
            push_u32(&mut central, size);
            push_u16(&mut central, name_len);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, ZIP_UNIX_FILE_ATTR);
            push_u32(&mut central, local_offset);
            central.extend_from_slice(name_bytes);
        }

        let cd_offset = buf.len() as u32;
        let cd_size = central.len() as u32;
        buf.extend_from_slice(&central);

        push_u32(&mut buf, ZIP_EOCD_SIG);
        push_u16(&mut buf, 0);
        push_u16(&mut buf, 0);
        push_u16(&mut buf, entries.len() as u16);
        push_u16(&mut buf, entries.len() as u16);
        push_u32(&mut buf, cd_size);
        push_u32(&mut buf, cd_offset);
        push_u16(&mut buf, 0);
        buf
    }

    #[test]
    fn deflate_and_stored_zip_roundtrip() {
        let mut writer = ZipWriter::new(Utc::now());
        let big = "hello world! ".repeat(500);
        writer
            .add_file("manifest.json", b"{\"version\":1}")
            .unwrap();
        writer
            .add_file("sessions/claude/1/a.jsonl", big.as_bytes())
            .unwrap();
        writer.add_file("empty.txt", b"").unwrap();
        let archive = writer.finish().unwrap();

        let files = read_zip_bytes(&archive).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files["manifest.json"], b"{\"version\":1}");
        assert_eq!(files["sessions/claude/1/a.jsonl"], big.as_bytes());
        assert_eq!(files["empty.txt"], b"");

        let stored = build_stored_zip(&[("notes.txt", b"stored payload")]);
        let stored_files = read_zip_bytes(&stored).unwrap();
        assert_eq!(stored_files["notes.txt"], b"stored payload");
    }

    #[test]
    fn zip_reader_verifies_crc32() {
        let mut writer = ZipWriter::new(Utc::now());
        writer.add_file("a.txt", b"original content").unwrap();
        let mut archive = writer.finish().unwrap();

        // Corrupt a byte in the CRC32 field of the Central Directory header.
        let cd_pos = archive
            .windows(4)
            .position(|w| w == ZIP_CENTRAL_HEADER_SIG.to_le_bytes())
            .unwrap();
        archive[cd_pos + 16] ^= 0xff;

        let err = read_zip_bytes(&archive).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("CRC32"));
    }

    #[test]
    fn zip_reader_rejects_path_traversal_and_absolute_paths() {
        for bad in [
            "../evil.txt",
            "sessions/../../evil.txt",
            "/etc/passwd",
            "\\Windows\\evil.txt",
            "sessions\\..\\evil.txt",
            "C:\\evil.txt",
        ] {
            let zip = build_stored_zip(&[(bad, b"nope")]);
            let err = read_zip_bytes(&zip).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidData,
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn path_encoding_matches_claude_and_omp_conventions() {
        let home = Path::new("/home/neuralnine");
        assert_eq!(
            encode_claude_project_dir("/home/neuralnine"),
            "-home-neuralnine"
        );
        assert_eq!(
            encode_claude_project_dir("/home/neuralnine/.npm-global"),
            "-home-neuralnine--npm-global"
        );
        assert_eq!(
            encode_claude_project_dir("/home/neuralnine/code/llm_examples"),
            "-home-neuralnine-code-llm-examples"
        );

        assert_eq!(encode_omp_session_dir("/home/neuralnine", home), "-");
        assert_eq!(
            encode_omp_session_dir("/home/neuralnine/Desktop/projects/project_1", home),
            "-Desktop-projects-project_1"
        );
        assert_eq!(encode_omp_session_dir("/tmp", home), "-tmp");
        assert_eq!(
            encode_omp_session_dir("/home/neuralnine2/foo", home),
            "-home-neuralnine2-foo"
        );
    }

    fn make_sample_fixtures(src: &Path) -> Vec<Session> {
        let ts = DateTime::parse_from_rfc3339("2026-11-15T10:30:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let claude_path = src.join("claude-111.jsonl");
        fs::write(
            &claude_path,
            concat!(
                "{\"type\":\"user\",\"sessionId\":\"claude-111\",\"cwd\":\"/home/alice/proj\",\"timestamp\":\"2026-11-15T10:30:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Fix parser bug\"}}\n",
                "{\"type\":\"assistant\",\"sessionId\":\"claude-111\",\"cwd\":\"/home/alice/proj\",\"timestamp\":\"2026-11-15T10:30:05Z\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Fixed the parser.\"}]}}\n"
            ),
        )
        .unwrap();

        let codex_path = src.join("rollout-2026-11-15T10-30-00-codex-222.jsonl");
        fs::write(
            &codex_path,
            concat!(
                "{\"type\":\"session_meta\",\"timestamp\":\"2026-11-15T10:30:00Z\",\"payload\":{\"id\":\"codex-222\",\"cwd\":\"/home/alice/proj\"}}\n",
                "{\"type\":\"response_item\",\"timestamp\":\"2026-11-15T10:30:02Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Add CLI flags\"}]}}\n"
            ),
        )
        .unwrap();

        let omp_path = src.join("2026-11-15T10-30-00Z_omp-333.jsonl");
        fs::write(
            &omp_path,
            concat!(
                "{\"type\":\"session\",\"version\":3,\"id\":\"omp-333\",\"timestamp\":\"2026-11-15T10:30:00Z\",\"cwd\":\"/home/alice/proj\"}\n",
                "{\"type\":\"message\",\"timestamp\":\"2026-11-15T10:30:03Z\",\"message\":{\"role\":\"user\",\"content\":\"Refactor zip writer\"}}\n"
            ),
        )
        .unwrap();

        let agy_path = src.join("transcript.jsonl");
        fs::write(
            &agy_path,
            concat!(
                "{\"type\":\"USER_INPUT\",\"created_at\":\"2026-11-15T10:30:00Z\",\"content\":\"<USER_REQUEST>Build export feature</USER_REQUEST>\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-15T10:30:04Z\",\"response\":\"Working on export.\"}\n"
            ),
        )
        .unwrap();

        vec![
            Session::new(
                "claude-111".to_string(),
                Tool::Claude,
                "Fix parser bug".to_string(),
                Some("/home/alice/proj".to_string()),
                Some(ts),
                claude_path,
                vec![
                    PreviewMessage {
                        is_user: true,
                        text: "Fix parser bug".to_string(),
                    },
                    PreviewMessage {
                        is_user: false,
                        text: "Fixed the parser.".to_string(),
                    },
                ],
            ),
            Session::new(
                "codex-222".to_string(),
                Tool::Codex,
                "Add CLI flags".to_string(),
                Some("/home/alice/proj".to_string()),
                Some(ts),
                codex_path,
                vec![PreviewMessage {
                    is_user: true,
                    text: "Add CLI flags".to_string(),
                }],
            ),
            Session::new(
                "omp-333".to_string(),
                Tool::Omp,
                "Refactor zip writer".to_string(),
                Some("/home/alice/proj".to_string()),
                Some(ts),
                omp_path,
                vec![PreviewMessage {
                    is_user: true,
                    text: "Refactor zip writer".to_string(),
                }],
            ),
            Session::new(
                "agy-444".to_string(),
                Tool::Agy,
                "Build export feature".to_string(),
                None,
                Some(ts),
                agy_path,
                vec![
                    PreviewMessage {
                        is_user: true,
                        text: "Build export feature".to_string(),
                    },
                    PreviewMessage {
                        is_user: false,
                        text: "Working on export.".to_string(),
                    },
                ],
            ),
        ]
    }

    #[test]
    fn export_and_native_import_roundtrip_and_agy_never_touches_gemini() {
        let src_dir = TempDir::new("src");
        let dst_home = TempDir::new("dst-native");
        let zip_path = src_dir.path().join("backup.zip");

        let mut sessions = make_sample_fixtures(src_dir.path());
        let mut src_meta = MetaStore::default();
        src_meta.set_alias(&mut sessions[0], Some("Parser Hotfix".to_string()));
        src_meta.create_and_assign_tag(&mut sessions[0], "backend", TagColor::Red);
        src_meta.create_and_assign_tag(&mut sessions[3], "export", TagColor::Magenta);
        src_meta.create_and_assign_group(&mut sessions[2], "Business");
        src_meta.toggle_star(&mut sessions[1]);

        let refs: Vec<&Session> = sessions.iter().collect();
        let exp = export_sessions(&refs, &src_meta, &zip_path).unwrap();
        assert_eq!(exp.session_count, 4);
        assert!(exp.bytes > 0);

        // Pre-populate destination meta with an existing alias and tag color that MUST NOT be overwritten.
        let dst_meta_path = dst_home.path().join(".local/share/thrdr/meta.json");
        let mut dst_meta = MetaStore::default();
        dst_meta.tags.insert("backend".to_string(), TagColor::Green);
        dst_meta.sessions.insert(
            "claude:claude-111".to_string(),
            crate::meta::SessionMeta {
                alias: Some("Keep Existing Alias".to_string()),
                tags: vec!["local".to_string()],
                group: None,
                starred: false,
            },
        );

        let remapped = dst_home.path().join("work/my_app");
        let imp = import_archive(
            &zip_path,
            dst_home.path(),
            &mut dst_meta,
            &dst_meta_path,
            ImportMode::Native,
            Some(&remapped),
        )
        .unwrap();

        assert_eq!(imp.imported_native, 3);
        assert_eq!(imp.imported_handoff, 1);
        assert_eq!(imp.skipped_existing, 0);
        // Existing alias for claude-111 preserved, existing tag color for backend preserved.
        assert_eq!(dst_meta.tag_color("backend"), TagColor::Green);
        assert_eq!(dst_meta.tag_color("export"), TagColor::Magenta);
        assert_eq!(
            dst_meta.sessions["claude:claude-111"].alias.as_deref(),
            Some("Keep Existing Alias")
        );
        assert_eq!(
            dst_meta.sessions["claude:claude-111"].tags,
            vec!["backend", "local"]
        );
        assert!(dst_meta.sessions["codex:codex-222"].starred);
        assert_eq!(
            dst_meta.sessions["omp:omp-333"].group.as_deref(),
            Some("Business")
        );
        assert_eq!(dst_meta.all_group_names(), vec!["Business"]);

        // CRITICAL: ~/.gemini must NEVER be created or written to!
        assert!(!dst_home.path().join(".gemini").exists());

        // Check native destinations + agy handoff destination.
        let expected_claude = dst_home
            .path()
            .join(".claude/projects")
            .join(encode_claude_project_dir(&remapped.to_string_lossy()))
            .join("claude-111.jsonl");
        assert!(expected_claude.is_file());

        let expected_codex = dst_home
            .path()
            .join(".codex/sessions/2026/11/15/rollout-2026-11-15T10-30-00-codex-222.jsonl");
        assert!(expected_codex.is_file());

        let expected_omp = dst_home
            .path()
            .join(".omp/agent/sessions/-work-my_app/2026-11-15T10-30-00Z_omp-333.jsonl");
        assert!(expected_omp.is_file());

        let agy_imported_dir = dst_home
            .path()
            .join(".local/share/thrdr/imported/agy_agy-444");
        assert!(agy_imported_dir.join("imported.json").is_file());
        assert!(agy_imported_dir.join("transcript.jsonl").is_file());
        assert!(agy_imported_dir.join("transcript.md").is_file());

        // Re-importing skips all 4 without overwriting!
        fs::write(&expected_claude, b"SENTINEL").unwrap();
        let second = import_archive(
            &zip_path,
            dst_home.path(),
            &mut dst_meta,
            &dst_meta_path,
            ImportMode::Native,
            Some(&remapped),
        )
        .unwrap();
        assert_eq!(second.total_imported(), 0);
        assert_eq!(second.skipped_existing, 4);
        assert_eq!(fs::read(&expected_claude).unwrap(), b"SENTINEL");

        // Restore valid claude file and verify full discovery of all 4 sessions!
        fs::copy(src_dir.path().join("claude-111.jsonl"), &expected_claude).unwrap();
        let mut discovered = discover::load_all(dst_home.path(), None, false);
        dst_meta.apply_to_sessions(&mut discovered);
        assert_eq!(discovered.len(), 4);
        let agy_s = discovered.iter().find(|s| s.tool == Tool::Agy).unwrap();
        assert!(agy_s.imported_transcript.is_some());
        assert_eq!(agy_s.tags, vec!["export"]);
        assert_eq!(agy_s.messages.len(), 2);
        let claude_s = discovered.iter().find(|s| s.tool == Tool::Claude).unwrap();
        assert!(claude_s.imported_transcript.is_none());
        assert_eq!(claude_s.title, "Keep Existing Alias");
    }

    #[test]
    fn archive_only_mode_never_touches_harness_dirs_and_dedups_against_native() {
        let src_dir = TempDir::new("src-arch");
        let dst_home = TempDir::new("dst-arch");
        let zip_path = src_dir.path().join("archive.zip");

        let sessions = make_sample_fixtures(src_dir.path());
        let src_meta = MetaStore::default();
        let refs: Vec<&Session> = sessions.iter().collect();
        export_sessions(&refs, &src_meta, &zip_path).unwrap();

        let dst_meta_path = dst_home.path().join(".local/share/thrdr/meta.json");
        let mut dst_meta = MetaStore::default();
        let imp = import_archive(
            &zip_path,
            dst_home.path(),
            &mut dst_meta,
            &dst_meta_path,
            ImportMode::ArchiveOnly,
            None,
        )
        .unwrap();

        assert_eq!(imp.imported_native, 0);
        assert_eq!(imp.imported_handoff, 4);
        assert!(!dst_home.path().join(".claude").exists());
        assert!(!dst_home.path().join(".codex").exists());
        assert!(!dst_home.path().join(".omp").exists());
        assert!(!dst_home.path().join(".gemini").exists());

        let discovered = discover::load_all(dst_home.path(), None, false);
        assert_eq!(discovered.len(), 4);
        assert!(discovered.iter().all(|s| s.imported_transcript.is_some()));

        // If a native session with the same (tool, id) exists, discover skips the imported duplicate.
        let native_claude_dir = dst_home.path().join(".claude/projects/-tmp");
        fs::create_dir_all(&native_claude_dir).unwrap();
        fs::copy(
            src_dir.path().join("claude-111.jsonl"),
            native_claude_dir.join("claude-111.jsonl"),
        )
        .unwrap();

        let after_native = discover::load_all(dst_home.path(), None, false);
        assert_eq!(after_native.len(), 4);
        let claude_s = after_native
            .iter()
            .find(|s| s.tool == Tool::Claude)
            .unwrap();
        assert!(claude_s.imported_transcript.is_none());
    }

    #[test]
    fn exported_zip_is_compatible_with_standard_unzip() {
        let src_dir = TempDir::new("unzip-compat");
        let zip_path = src_dir.path().join("compat.zip");
        let sessions = make_sample_fixtures(src_dir.path());
        let refs: Vec<&Session> = sessions.iter().collect();
        export_sessions(&refs, &MetaStore::default(), &zip_path).unwrap();

        if let Ok(output) = std::process::Command::new("unzip")
            .args(["-t"])
            .arg(&zip_path)
            .output()
        {
            assert!(
                output.status.success(),
                "unzip -t failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn write_handoff_transcript_writes_markdown_atomically_under_handoffs_dir() {
        let base = TempDir::new("handoff-md");
        let ts = DateTime::parse_from_rfc3339("2026-11-15T10:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut session = Session::new(
            "abc/..123:def".to_string(),
            Tool::Claude,
            "Fix token refresh".to_string(),
            Some("/home/alice/proj".to_string()),
            Some(ts),
            base.path().join("raw.jsonl"),
            vec![
                PreviewMessage {
                    is_user: true,
                    text: "Why is refresh failing?".to_string(),
                },
                PreviewMessage {
                    is_user: false,
                    text: "The expiry check was inverted.".to_string(),
                },
            ],
        );
        session.set_tags(vec!["auth".to_string()]);

        let out_path = write_handoff_transcript(&session, base.path()).unwrap();
        let expected_path = base.path().join("handoffs").join("claude_abc___123_def.md");
        assert_eq!(out_path, expected_path);
        assert!(out_path.is_file());

        let contents = fs::read_to_string(&out_path).unwrap();
        assert_eq!(contents, render_transcript_markdown(&session));
        assert!(contents.contains("# Fix token refresh"));
        assert!(contents.contains("## User"));
        assert!(contents.contains("Why is refresh failing?"));
        assert!(contents.contains("## Assistant"));
        assert!(contents.contains("The expiry check was inverted."));

        // No stray temp files or harness dirs created.
        let entries: Vec<_> = fs::read_dir(base.path().join("handoffs"))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(entries.len(), 1);
        assert!(!base.path().join(".gemini").exists());
        assert!(!base.path().join(".claude").exists());
        assert!(!base.path().join(".codex").exists());
        assert!(!base.path().join(".omp").exists());
    }
}
