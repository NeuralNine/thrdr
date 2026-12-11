<p align="center">
  <img src="assets/logo.jpg" alt="thrdr logo" width="160" />
</p>

<h3 align="center">A local TUI session finder &amp; organizer for coding agents.</h3>

<p align="center">
  Fuzzy-search titles, folders, and chat history across Claude Code, Codex, Antigravity (<code>agy</code>), and <code>omp</code>—then press Enter to resume right where you left off.
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="thrdr TUI screenshot" width="900" />
</p>

## Features

- **Unified session discovery** — scans local `.jsonl` session files across multiple coding agents in parallel with zero config.
- **Instant search &amp; highlighting** — phrase-first and fuzzy matching across titles, tags, project folders, and full chat history, with matched text highlighted and auto-scrolled into view.
- **Markdown preview &amp; in-session search** — styled headings, inline code, tinted code blocks, and `Ctrl+/` search inside the selected conversation.
- **Live filtering** — slice sessions by tool (`Tab`), tag (`Shift+Tab`), time window (`Ctrl+T`), or project folder (`Ctrl+F`).
- **Rename &amp; colored tags** — give sessions `thrdr`-only display titles (`Ctrl+R`) and custom colored tags (`Ctrl+G`) with a live swatch picker, stored locally in `~/.local/share/thrdr/meta.json`.
- **Export &amp; import** — bundle selected or filtered sessions into standard `.zip` archives (`Ctrl+E` or `--export` / `--import`) with `manifest.json`, raw logs, and readable markdown transcripts; supports native restore (`claude`, `codex`, `omp`), `agy -i` interactive handoff, and `--archive` read-only mode.
- **Settings &amp; subagent tree** — `Ctrl+O` settings menu (`~/.config/thrdr/config.json`) with default filters and optional tree-nested subagent threads (hidden by default).
- **Native CLI resume** — pressing `Enter` hands the terminal directly to each tool's official unmodified CLI via `exec()` in the session's original working directory.
- **100% local &amp; private** — never touches auth/login files, never overwrites existing session files, keeps `~/.gemini/` strictly read-only, and makes zero network requests.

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
cargo install thrdr
```

Or install directly from GitHub:

```bash
cargo install --git https://github.com/NeuralNine/thrdr
```

Or build from source:

```bash
git clone https://github.com/NeuralNine/thrdr.git
cd thrdr
cargo install --path .
```

## Usage

```bash
thrdr                                # open the interactive TUI
thrdr redis cache                    # open TUI with an initial search query
thrdr --tool claude --tag backend    # start filtered by harness and tag
thrdr --list cache -n 10             # print matches to stdout (script/pipe friendly)
thrdr --export backup.zip            # export matching sessions to a .zip archive
thrdr --import backup.zip            # restore sessions (native for claude/codex/omp, handoff for agy)
thrdr --import backup.zip --archive  # import read-only into thrdr without touching harness dirs
```

## Keybindings

| Key | Action |
| --- | --- |
| Type | Live search across titles, tags, folders, and chat content |
| `↑` / `↓` or `Ctrl+k` / `Ctrl+j` | Move selection up / down |
| `Enter` | Resume selected session via its official CLI |
| `Tab` | Cycle tool filter (`all` → `claude` → `codex` → `agy` → `omp`) |
| `Shift+Tab` | Cycle tag filter |
| `Ctrl+t` | Cycle time range (`all` → `24h` → `7d` → `30d`) |
| `Ctrl+f` | Toggle project folder sidebar |
| `Ctrl+r` | Rename selected session (`thrdr`-only alias) |
| `Ctrl+g` | Add, toggle, delete, and recolor tags (`←`/`→` swatch picker) |
| `Ctrl+e` | Select/export mode (`Space` mark, `a` all filtered, `Enter` export, `i` import) |
| `Ctrl+o` | Open settings menu |
| `Ctrl+/` | Search within the selected session (`Enter`/`↑`/`↓` to step matches) |
| `Alt+j` / `Alt+k` or `Alt+↓` / `Alt+↑` | Scroll preview pane |
| `Esc` | Clear search / clear filters / quit |

## Roadmap

- Compact dmenu-style popup mode for quick lookups
- Persistent SQLite FTS5 index for instant cold starts on very large histories
- Prebuilt GitHub Release binaries and Homebrew formula

## License

MIT — see [LICENSE](LICENSE).
