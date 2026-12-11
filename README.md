<p align="center">
  <img src="assets/logo.jpg" alt="thrdr logo" width="180" />
</p>

<h3 align="center">A local TUI session finder &amp; organizer for coding agents.</h3>

<p align="center">
  Fuzzy-search titles, folders, and chat history across Claude Code, Codex, Antigravity (<code>agy</code>), and <code>omp</code>—then press Enter to resume right where you left off.
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="thrdr TUI screenshot" width="900" />
</p>

## Features

- **Unified session discovery** — scans local `.jsonl` session files across multiple coding agents with zero config.
- **Instant search &amp; highlighting** — phrase-first and fuzzy matching across titles, project folders, and full chat history, with matched text highlighted and auto-scrolled into view.
- **Markdown preview &amp; in-session search** — styled headings, inline code, tinted code blocks, and `Ctrl+/` search inside the selected conversation.
- **Live filtering** — slice sessions by tool (`Tab`), time window (`Ctrl+T`), or project folder (`Ctrl+F`).
- **Native CLI resume** — pressing `Enter` hands the terminal directly to each tool's official unmodified CLI in the session's original working directory.
- **100% local &amp; read-only** — never touches auth/login files, never modifies agent files, and makes zero network requests.

## Supported Harnesses

| Harness | Local session path | Resume command |
| --- | --- | --- |
| **Claude Code** | `~/.claude/projects/*/*.jsonl` | `claude --resume <id>` |
| **Codex** | `~/.codex/sessions/**/*.jsonl` | `codex resume <id>` |
| **Antigravity** | `~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl` | `agy --resume <id>` |
| **omp** | `~/.omp/agent/sessions/*/*.jsonl` | `omp --resume=<path>` |

## Installation

Requires a Rust toolchain ([rustup.rs](https://rustup.rs)).

```bash
git clone https://github.com/NeuralNine/thrdr.git
cd thrdr
cargo install --path .
```

Or run directly during development:

```bash
cargo run
```

## Usage

```bash
thrdr                       # open the interactive TUI
thrdr redis cache           # open TUI with an initial search query
thrdr --tool claude         # start filtered to a single harness
thrdr --list cache -n 10    # print matches to stdout (script/pipe friendly)
```

## Keybindings

| Key | Action |
| --- | --- |
| Type | Live search across titles, folders, and chat content |
| `↑` / `↓` or `Ctrl+k` / `Ctrl+j` | Move selection up / down |
| `Enter` | Resume selected session via its official CLI |
| `Tab` | Cycle tool filter (`all` → `claude` → `codex` → `agy` → `omp`) |
| `Ctrl+t` | Cycle time range (`all` → `24h` → `7d` → `30d`) |
| `Ctrl+f` | Toggle project folder sidebar |
| `Ctrl+/` | Search within the selected session (`Enter`/`↑`/`↓` to step matches) |
| `Alt+j` / `Alt+k` or `Alt+↓` / `Alt+↑` | Scroll preview pane |
| `Esc` | Clear search / clear filters / quit |

## Roadmap

- Custom colored text labels and label filtering
- Compact dmenu-style popup mode for quick lookups
- Persistent SQLite FTS5 index for instant cold starts on very large histories
