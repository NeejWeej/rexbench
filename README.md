# Rexbench

*A fast, mouse-first, VS Code/IntelliJ-style workbench and plugin for [Rex](https://superlogical.com). Not affiliated with Superlogical.*

One **1.7 MB compiled Rust binary** + a native Rex Lua plugin (`lua/rexbench.lua`). No `yazi`, `micro`, `fzf`, `glow`, `jq`, or Python venvs required — just Rex and `git` (plus optional `rg`, `lazygit`, and LSP servers like `ty`/`rust-analyzer`).

Works **both ways**:
- **Wrap your current tab in-place**: press **Cmd+Shift+B** (or run `rexbench` / `rexbench here`) right inside your active terminal/agent tab — your live terminal moves cleanly into the bottom `rb-term` slot with the Sidebar on the left and Editor above it, without restarting your chat!
- **On-demand sidebar in any Rex tab**: press **Cmd+Shift+E** to toggle just the git-colored project tree; click a file to open the editor above your terminal.
- **Fresh workbench tab**: run `rexbench ~/my-project` (or `rexbench new`) to open a dedicated self-healing workbench tab (`Files | Editor / Terminal`).

```text
┌ Files ─────────────────────┬ Editor ────────────────────────────────┐
│ Find  Search  Git   Split  │ main.rs ×  README.md ● ×  [Wrap] [Diff]│
│ ▾ CHANGED (2)   Compare ▾  ├────────────────────────────────────────┤
│   M  sidebar.rs     src/   │  1 │ fn main() {                       │
│   ?  notes.md              │  2 │▌    println!("fast & clean");     │
│ ▾ FILES · project          │  3 │ }                                 │
│   ▾ src/                   │                                        │
│     sidebar.rs         M   │  ✓ Saved 14:03:22 · src › main.rs      │
│ ▸ COMMITS           All ▾  ├ Terminal ──────────────────────────────┤
│ + New  History + Shell Help│ $ claude                               │
└────────────────────────────┴────────────────────────────────────────┘
```

## What it does

- **Unified live theme (light & dark)**: reads Rex's exact background/foreground via OSC 10/11 and reacts live to Rex light/dark switches (`CSI ?997`). Every pane shares the same cohesive UI.
- **Accordion Sidebar (`CHANGED` · `FILES` · `COMMITS`) + Workspace Trust**: strictly scoped to the current workspace with a clean 1-row header, VS Code-style Workspace Trust (`🔒 Restricted (LSP off)` until you click **`Trust`**), a GitLens-style flat `CHANGED` file list (`Compare ▾` any commit/branch), compact single-child folder folding (`a/b/c`), clickable `COMMITS` history, full vertical + horizontal scrolling (right & bottom scrollbars + `Shift+wheel`), inline `+File` / `+Dir` / `Rename` / `Del`, and a plain-English footer (`+ New`, `History`, `+ Shell`, `Help`).
- **Safe External File Access**: type `~/path`, `/path`, or `../path` in Quick Open (`Cmd+Shift+O`), or `dir:~/other` in Project Search (`Cmd+Shift+F`), to intentionally search or inspect files outside your workspace — external files automatically open in **read-only** mode with a one-click **`Unlock Edit`** pill.
- **Unified Editor & Viewer**:
  - Ropey-backed editing with stateful multiline syntax highlighting (20+ languages, `/* */`, `"""`, `` ` ``), autosave (1 s), plain-English `"✓ Saved HH:MM:SS"` / `"● NOT SAVED YET"` status, live git gutter with **clickable hunk peek & one-click revert**, inline **Find & Replace** (`Cmd+F` / `Cmd+H` with match count, `Aa`, `Replace`, `Replace All`), **Soft Word Wrap** (`Wrap` pill / `Alt+Z`), bottom + right clickable scrollbars, click/drag/double-click/triple-click selection, and real Mac `Cmd+S` / `Cmd+Z` / `Shift+Cmd+Z` / `Cmd+F` / `Cmd+H` / `Cmd+W` via Kitty keyboard protocol.
  - Native rendered **Markdown** (`pulldown-cmark` headings, checkboxes, tables, highlighted code blocks) + inline **Kitty graphics images** in the exact same tabbed pane.
  - Unlimited **side-by-side editor splits** + one-click tab pop-out (`◫`).
  - Automatic **File History** snapshots with visual diff-and-restore.
  - **Go to definition** (`F12`, right-click, `Option/Ctrl/Cmd+Click`) via built-in LSP (`ty` / `basedpyright` / `pyright` / `uvx ty server` for Python, `rust-analyzer`, `gopls`, `typescript-language-server`, `clangd`, `lua-language-server`, `zls`, plus custom `lsp_servers` overrides in `~/.local/state/rexbench/settings.json` and an instant symbol fallback) with a lit clickable `◀ Back` pill, plus background Python `ruff`/`ty` diagnostics.
- **Built-in floating modals**:
  - **Quick Open & Commands (`Cmd+Shift+O` / `Ctrl+P`)**: fuzzy file finder (`file.rs:42`), `> commands`, live preview.
  - **Project Search (`Cmd+Shift+F`)**: powered by `rg` (with pure-Rust fallback), clickable file-extension, Match case, Whole word, and Regex pills, plus `in:`/`not:` path globs.
  - **Built-in Git (`Cmd+Shift+G`)**: stage, unstage, discard (with confirmation), inspect live diffs, compare against **any branch or commit** (`Compare… ▾` / `b`), commit inline — plus a one-click `lazygit ↗` button if installed.
  - **File History** & **Help (`?` / `F1`)**.
- **Hard to break & tiny footprint**: ~3.6 MB RSS per pane (~11 MB whole workbench), Unix-socket IPC, cross-platform self-healing guard (no `/proc`).

## Install

Requires Rex, `git`, and Rust (`cargo`) to build from source. Optional: `rg`, `lazygit`, `ty`/`ruff` (or `rust-analyzer`).

```sh
./install.sh
```

Want to reclaim the `target/` build directory right after installing the 1.6 MB binary?

```sh
./install.sh --clean
```

`install.sh` builds `target/release/rexbench`, copies it to `~/.local/bin/rexbench`, writes `~/.config/rex/rexbench.lua`, adds `require("rexbench").setup{}` to `~/.config/rex/init.lua` (with a backup), and runs `rex config reload`.

To uninstall:

```sh
./uninstall.sh          # remove binary & Rex plugin loader
./uninstall.sh --purge  # also delete ~/.local/state/rexbench
```

## Shortcuts & Commands

Almost everything is a clickable button in the sidebar or tab bar. Keyboard shortcuts (work anywhere once installed):

| Shortcut | Action |
|---|---|
| `Cmd+Shift+E` | Open, focus, or hide the file tree in **any** Rex tab |
| `Cmd+Shift+B` | Toggle full workbench on/off in **this** tab (keeps your live terminal intact) |
| `Cmd+Shift+O` / `Ctrl+P` | Quick Open file (`name:42`) or `> command` |
| `Cmd+Shift+F` / `Ctrl+Shift+F` | Search text across the project |
| `Cmd+Shift+G` / `Ctrl+G` | Built-in Git changes, diff & commit |
| `Ctrl+Cmd+←` / `Ctrl+Cmd+→` | Make sidebar narrower / wider |
| `Cmd+S` / `Cmd+Z` / `Shift+Cmd+Z` | Save / Undo / Redo inside Rexbench editors |
| `Cmd+F` / `Cmd+H` / `Cmd+W` / `Cmd+/` / `Cmd+D` | Find / Find & Replace / Close tab / Comment / Duplicate |
| `Alt+Z` / `Wrap` pill | Toggle soft word wrap in the editor |
| `F12` / Right-click / `Cmd+Click` | Go to definition (`Ctrl+B` or `◀ Back` returns) |

From any terminal inside Rex:
- `rexbench [DIR]` — open a full workbench tab (or repair the current one)
- `rexbench open FILE[:LINE[:COL]]` — open a file in this tab's editor
- `rexbench compare` — open the GitLens-style branch/commit picker to compare working tree against any ref
- `rexbench whereami` — tells AI agents whether they're inside a Rexbench tab

## Development & Tests

```sh
cargo test --offline
cargo build --release --offline
```

See [docs/HISTORY.md](docs/HISTORY.md) for architecture decisions and verification notes, and [AGENTS.md](AGENTS.md) for working rules when developing Rexbench from inside Rexbench.

## License

[MIT](LICENSE)
