mod discover;
mod meta;
mod model;
mod resume;
mod search;
mod tui;

use clap::Parser;

use crate::meta::{MetaStore, Settings};
use crate::model::Tool;
use crate::search::Filters;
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

    /// Print matches to stdout instead of opening the interactive TUI
    #[arg(short, long)]
    list: bool,

    /// Maximum results in --list mode
    #[arg(short = 'n', long, default_value_t = 25)]
    limit: usize,
}

fn main() {
    let cli = Cli::parse();

    let Some(home) = dirs::home_dir() else {
        eprintln!("thrdr: could not determine home directory");
        std::process::exit(1);
    };

    let meta_path = MetaStore::default_path()
        .unwrap_or_else(|| home.join(".thrdr").join("meta.json"));
    let meta = MetaStore::load(&meta_path);

    let settings_path = Settings::default_path()
        .unwrap_or_else(|| home.join(".thrdr").join("config.json"));
    let settings = Settings::load(&settings_path);

    let query = cli.query.join(" ");
    let initial_tool = cli.tool.or(settings.default_tool);
    let initial_tag = cli.tag.as_deref().and_then(meta::normalize_tag);

    if cli.list {
        let mut sessions = discover::load_all(&home, initial_tool, settings.show_subagents);
        meta.apply_to_sessions(&mut sessions);
        let filters = Filters {
            time_range: settings.default_time_range,
            tag: initial_tag,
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
            println!(
                "{prefix}[{:<6}]  {}  {}  ({}){tags_suffix}",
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

    let opts = RunOptions {
        sessions,
        home,
        initial_query: query,
        initial_tool,
        initial_tag,
        meta,
        meta_path,
        settings,
        settings_path,
    };

    match tui::run(opts) {
        Ok(Some(session)) => {
            if let Err(err) = resume::resume_session(&session) {
                eprintln!(
                    "thrdr: failed to run `{}`: {err}",
                    resume::command_preview(&session)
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
