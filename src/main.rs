mod discover;
mod model;
mod resume;
mod search;
mod tui;

use clap::Parser;

use crate::model::Tool;
use crate::search::Filters;

/// Local session finder & organizer for coding agents.
#[derive(Parser)]
#[command(name = "thrdr", version, about)]
struct Cli {
    /// Initial search terms (matches titles, folders, and chat content)
    query: Vec<String>,

    /// Filter by coding agent
    #[arg(short, long, value_enum)]
    tool: Option<Tool>,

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

    let query = cli.query.join(" ");

    if cli.list {
        let sessions = discover::load_all(&home, cli.tool);
        let hits = search::search(&sessions, &query, &Filters::default());
        for hit in hits.iter().take(cli.limit) {
            let s = &sessions[hit.index];
            println!(
                "[{:<6}]  {}  {}  ({})",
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

    // Load all tools in TUI mode so Tab can cycle filters live; pass cli.tool as initial filter.
    let sessions = discover::load_all(&home, None);
    match tui::run(sessions, home, query, cli.tool) {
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
