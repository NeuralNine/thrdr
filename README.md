<p align="center">
  <img src="assets/logo.jpg" alt="thrdr logo" width="160" />
</p>

<h3 align="center">A local TUI session finder &amp; organizer for coding agents.</h3>

<p align="center">
  Search, tag, rename, and export coding-agent sessions across harnesses. Press Enter to resume where you left off.
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="thrdr TUI screenshot" width="900" />
</p>

## Features

- Scans local `.jsonl` session files across coding agents in parallel with no setup.
- Phrase and fuzzy search across titles, tags, folders, and chat history, with match highlighting and auto-scroll.
- Markdown preview with in-session search (`Ctrl+/`).
- Filter by tool (`Tab`), tag (`Shift+Tab`), time range (`Ctrl+T`), or folder (`Ctrl+F`).
- Local `thrdr`-only display titles (`Ctrl+R`) and colored tags (`Ctrl+G`) saved in `~/.local/share/thrdr/meta.json`.
- Export and import `.zip` backups (`Ctrl+E`, `--export`, `--import`) containing `manifest.json`, raw logs, and markdown transcripts. Restores natively for `claude`, `codex`, and `omp`, uses interactive handoff (`agy -i`) for `agy`, and supports `--archive` read-only imports.
- Settings menu (`Ctrl+O`, `~/.config/thrdr/config.json`) with default filters and optional tree-nested subagent threads.
- Resumes sessions directly through each tool's official CLI via `exec()` in the original working directory.
- Fully local: never touches auth files, never overwrites existing sessions, keeps `~/.gemini/` read-only, and makes no network requests.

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

[MIT](LICENSE)
