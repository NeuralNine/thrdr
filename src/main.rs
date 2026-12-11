mod discover;
mod meta;
mod model;
mod resume;
mod search;
mod transfer;
mod tui;

use std::path::PathBuf;

use clap::Parser;

use crate::meta::{MetaStore, Settings};
use crate::model::{Session, Tool};
use crate::resume::LaunchAction;
use crate::search::Filters;
use crate::transfer::ImportMode;
use crate::tui::RunOptions;

/// Local session finder & organizer for coding agents.
#[derive(Parser)]
#[command(name = "thrdr", version, about)]
struct Cli {
    /// Initial search terms (matches titles, folders, tags, and chat content)
    query: Vec<String>,

    /// Filter by coding agent
    #[arg(short, long, value_enum)]
    tool: Option<Tool>,

    /// Filter by tag
    #[arg(long)]
    tag: Option<String>,

    /// Filter by group
    #[arg(long)]
    group: Option<String>,

    /// Show only starred sessions
    #[arg(long)]
    starred: bool,

    /// Print matches to stdout instead of opening the interactive TUI
    #[arg(short, long)]
    list: bool,

    /// Maximum results in --list mode
    #[arg(short = 'n', long, default_value_t = 25)]
    limit: usize,

    /// Export matching sessions to a portable .zip archive
    #[arg(long, value_name = "ZIP", conflicts_with = "import")]
    export: Option<PathBuf>,

    /// Import sessions from a thrdr .zip archive
    #[arg(long, value_name = "ZIP", conflicts_with = "export")]
    import: Option<PathBuf>,

    /// With --import, store all sessions in thrdr's archive directory instead of harness dirs
    #[arg(long, requires = "import")]
    archive: bool,

    /// With --import, remap project folder path for Claude/omp native restore
    #[arg(long, value_name = "DIR", requires = "import")]
    remap_dir: Option<PathBuf>,
}

fn main() {
    let cli = Cli::parse();

    let Some(home) = dirs::home_dir() else {
        eprintln!("thrdr: could not determine home directory");
        std::process::exit(1);
    };

    let meta_path = MetaStore::default_path()
        .unwrap_or_else(|| home.join(".thrdr").join("meta.json"));
    let mut meta = MetaStore::load(&meta_path);

    let settings_path = Settings::default_path()
        .unwrap_or_else(|| home.join(".thrdr").join("config.json"));
    let settings = Settings::load(&settings_path);

    let query = cli.query.join(" ");
    let initial_tool = cli.tool.or(settings.default_tool);
    let initial_tag = cli.tag.as_deref().and_then(meta::normalize_tag);
    let initial_group = cli
        .group
        .as_deref()
        .and_then(|g| meta.find_group(g).or_else(|| meta::normalize_group(g)));

    if let Some(export_zip) = cli.export {
        let mut sessions = discover::load_all(&home, cli.tool, settings.show_subagents);
        meta.apply_to_sessions(&mut sessions);
        let filters = Filters {
            tool: cli.tool,
            tag: initial_tag,
            group: initial_group,
            starred_only: cli.starred,
            pin_starred: settings.pin_starred,
            include_subagents: settings.show_subagents,
            ..Filters::default()
        };
        let hits = search::search(&sessions, &query, &filters);
        let matched: Vec<&Session> = hits.iter().map(|h| &sessions[h.index]).collect();
        if matched.is_empty() {
            eprintln!("thrdr: no matching sessions to export");
            std::process::exit(1);
        }
        let dest = transfer::expand_tilde_path(&export_zip, &home);
        match transfer::export_sessions(&matched, &meta, &dest) {
            Ok(summary) => {
                let s = if summary.session_count == 1 { "" } else { "s" };
                println!(
                    "Exported {} session{s} to {} ({}).",
                    summary.session_count,
                    summary.path.display(),
                    transfer::format_bytes(summary.bytes)
                );
            }
            Err(err) => {
                eprintln!("thrdr: export failed: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(import_zip) = cli.import {
        let src = transfer::expand_tilde_path(&import_zip, &home);
        let remap = cli
            .remap_dir
            .as_deref()
            .map(|p| transfer::expand_tilde_path(p, &home));
        let mode = if cli.archive {
            ImportMode::ArchiveOnly
        } else {
            ImportMode::Native
        };
        match transfer::import_archive(&src, &home, &mut meta, &meta_path, mode, remap.as_deref()) {
            Ok(summary) => {
                let total = summary.total_imported();
                let s = if total == 1 { "" } else { "s" };
                println!(
                    "Imported {total} session{s} ({} native, {} handoff, {} skipped); merged {} alias(es), {} tag(s).",
                    summary.imported_native,
                    summary.imported_handoff,
                    summary.skipped_existing,
                    summary.aliases_merged,
                    summary.tags_merged
                );
            }
            Err(err) => {
                eprintln!("thrdr: import failed: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if cli.list {
        let mut sessions = discover::load_all(&home, initial_tool, settings.show_subagents);
        meta.apply_to_sessions(&mut sessions);
        let filters = Filters {
            time_range: settings.default_time_range,
            tag: initial_tag,
            group: initial_group,
            starred_only: cli.starred,
            pin_starred: settings.pin_starred,
            include_subagents: settings.show_subagents,
            ..Filters::default()
        };
        let hits = search::search(&sessions, &query, &filters);
        for hit in hits.iter().take(cli.limit) {
            let s = &sessions[hit.index];
            let tags_suffix = if s.tags.is_empty() {
                String::new()
            } else {
                let joined: Vec<String> = s.tags.iter().map(|t| format!("#{t}")).collect();
                format!("  [{}]", joined.join(" "))
            };
            let prefix = match hit.tree_branch {
                Some(b) => format!("  {b} "),
                None => String::new(),
            };
            let star_prefix = if s.starred { "★ " } else { "" };
            println!(
                "{prefix}[{:<6}]  {}  {star_prefix}{}  ({}){tags_suffix}",
                s.tool,
                s.display_date(),
                s.title,
                s.short_cwd(Some(&home))
            );
            if let Some(snippet) = &hit.snippet {
                println!("          ↳ {snippet}");
            }
        }
        let shown = hits.len().min(cli.limit);
        println!(
            "\nShowing {shown} of {} matching sessions ({} total on disk).",
            hits.len(),
            sessions.len()
        );
        return;
    }

    // Load all tools in TUI mode so Tab can cycle filters live; pass initial_tool as initial filter.
    let mut sessions = discover::load_all(&home, None, settings.show_subagents);
    meta.apply_to_sessions(&mut sessions);

    let handoff_base = transfer::data_dir_from_meta(&meta_path, &home);

    let opts = RunOptions {
        sessions,
        home,
        initial_query: query,
        initial_tool,
        initial_tag,
        initial_group,
        initial_starred: cli.starred,
        meta,
        meta_path,
        settings,
        settings_path,
    };

    match tui::run(opts) {
        Ok(Some(LaunchAction::Resume(session))) => {
            if let Err(err) = resume::resume_session(&session) {
                eprintln!(
                    "thrdr: failed to run `{}`: {err}",
                    resume::command_preview(&session)
                );
                std::process::exit(1);
            }
        }
        Ok(Some(LaunchAction::Handoff { session, target })) => {
            let transcript_path = match transfer::write_handoff_transcript(&session, &handoff_base)
            {
                Ok(path) => path,
                Err(err) => {
                    eprintln!("thrdr: failed to write handoff transcript: {err}");
                    std::process::exit(1);
                }
            };
            if let Err(err) = resume::handoff_session(&session, target, &transcript_path) {
                eprintln!(
                    "thrdr: failed to run `{}`: {err}",
                    resume::handoff_command_preview(target, &transcript_path)
                );
                std::process::exit(1);
            }
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("thrdr: TUI error: {err}");
            std::process::exit(1);
        }
    }
}
