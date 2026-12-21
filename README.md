# Rexbench

*A mouse-first, VS Code/IntelliJ-style workbench and plugin for [Rex](https://superlogical.com). Not affiliated with Superlogical.*

![Rexbench running on its own repository](docs/demo.svg)

Built as a **single compiled Rust binary** with minimal dependencies (7 direct crates, no async runtime or heavy TUI framework) plus a native Rex Lua plugin (`lua/rexbench.lua`). No external TUI stack required — just Rex and `git` (plus optional `rg`, `lazygit`, and language servers).

Works **both ways**:
- **In-place CLI or non-destructive wrap**: run `rexbench` / `rexbench .` right in your shell to open the workbench **in-place** (zero extra tab or stacked pane; inherits your `.venv`/env in memory and returns to your prompt on `Ctrl+Q` / **Cmd+Shift+B**). Or press **Cmd+Shift+B** (`rexbench wrap`) on any live terminal/coding agent to wrap it **side-by-side** without touching the running process, then press **Cmd+Shift+J** (or click the live `[● agent ▾]` pill in the editor) to float/minimize it to 0px in the background and re-dock anytime.
- **On-demand sidebar in any Rex tab**: press **Cmd+Shift+E** to toggle just the git-colored project tree; click a file to open the editor above your terminal.
- **Fresh workbench tab**: run `rexbench ~/my-project` (or `rexbench new`) to open a dedicated self-healing workbench tab (`Files | Editor / Terminal`).

## What it does

- **Unified live theme (light & dark)**: reads Rex's background/foreground via OSC 10/11 and reacts live to Rex light/dark switches (`CSI ?997`). Every pane shares the same cohesive UI.
- **Accordion Sidebar (`CHANGED` · `FILES` · `COMMITS`) + Workspace Trust**: strictly scoped to the current workspace with a clean 1-row header, VS Code-style Workspace Trust (`Restricted (LSP off)` until you click **`Trust`**), a flat `CHANGED` file list (`Compare ▾` against `HEAD` or any branch/commit), compact single-child folder folding (`a/b/c`), a clickable **`● Follow`** toggle on `FILES` (sync or lock folder view when switching editor files), clickable `COMMITS` history, vertical + horizontal scrolling (right & bottom scrollbars + `Shift+wheel`), inline `+File` / `+Dir` / `Rename` / `Del` (snapshots files to File History before delete), and a plain-English footer (`+ New`, `History`, `+ Shell`, `Help`).
- **Safe External File Access**: type `~/path`, `/path`, or `../path` in Quick Open (`Cmd+Shift+O`), or `dir:~/other` in Project Search (`Cmd+Shift+F`), to intentionally search or inspect files outside your workspace — external files automatically open in **read-only** mode with a one-click **`Unlock Edit`** pill.
- **Unified Editor & Viewer**:
  - Ropey-backed editing with stateful multiline syntax highlighting (20+ languages, `/* */`, `"""`, `` ` ``), autosave (1 s), plain-English `"✓ Saved HH:MM:SS"` / `"● NOT SAVED YET"` status, live git gutter with **clickable hunk peek, `▲`/`▼` hunk navigation & one-click revert**, multi-line block indent/unindent (`Tab`/`Shift+Tab`), VS Code-style **word/line navigation & editing** (`Option+←/→`, `Option+Backspace/Del`, `Option+↑/↓` move/duplicate lines, `Cmd+←/→/↑/↓`, smart `Cmd+/` comments including blank lines & HTML/CSS, auto-close pairs, comment continuation on Enter), **Shift+Click** range selection, a first-class **`⚙ Settings`** editor tab (live-synced across panes with 1-click `Open settings.json ↗`), inline **Find & Replace** (`Ctrl+F` / `Option+Cmd+F` / `Ctrl+H` with match count, `Aa`, `Replace`, `Replace All`), **Soft Word Wrap** (`Wrap` pill / `Alt+Z`), bottom + right clickable scrollbars, click/drag/double-click/triple-click selection, and non-conflicting Mac `Cmd+S` / `Cmd+Z` / `Shift+Cmd+Z` / `Option+Cmd+F` / `Cmd+/` via Kitty keyboard protocol (never overriding Rex's native `Cmd+W`, `Cmd+D`, `Cmd+F`, or `Cmd+Shift+T`).
  - Hardware `DECSTBM` scroll regions and BCE (`\x1b[K`) diff rendering to keep terminal traffic light on vertical scroll.
  - Native rendered **Markdown** (`pulldown-cmark` headings, checkboxes, tables, highlighted code blocks, **pure-Rust Unicode LaTeX math** for `$...$` / `$$...$$` including `\boxed{}` and right-aligned `\tag{}`, **clickable relative/anchor/web links with `◀ Back`**, centered wide-screen layout, scroll beyond EOF, and pure-Rust Unicode **Mermaid** diagrams for `flowchart`/`graph`, `sequenceDiagram`, `stateDiagram`, and `.mmd` files) + inline **Kitty graphics images** in the same tabbed pane.
  - **Built-in 1-click Live Server** (`Live ↗` / `↗ Browser` pill on `.html`/`.htm`/`.md`/`.svg`/images/GIFs, `> Live Server`, or `rexbench live`): hardened loopback-only (`127.0.0.1`) server with auto-reload on save, **Markdown + KaTeX browser viewer** (`/__rexbench_md` with offline Unicode fallback and rewritten relative `.md` links), workspace root jail, dotfile/secret blocking, Workspace Trust gating, automatic shutdown on Stop or tab close, and seamless SSH localhost forwarding via `rex open`.
  - **Normal VS Code-style Unified Tabs (Files + Embedded Terminals)**: Files and real PTY-backed integrated terminals live side by side in the same Row 0 tab bar (`▎ main.rs ×  live-demo.html ×  ❯ bash ×  +  ⬓`), with horizontal tab scrolling (`◀`/`▶` + wheel) so multiple files and terminals stay visible even on narrow iPad viewports. Switching between any file and terminal is **0ms in-memory** (zero Rex layout thrashing, tab bar never disappears). Press `Ctrl+T` / `+` for a new terminal tab, `Ctrl+W` / `×` to close, or click **`⬓`** anytime for a smooth mouse-draggable VS Code bottom split terminal right inside the editor pane.
  - Unlimited **side-by-side editor splits** + one-click tab pop-out (`◫`).
  - Automatic **File History** snapshots with visual diff-and-restore.
  - **Go to definition & LSP hover/diagnostics** (`F12`, right-click, `Option/Ctrl/Cmd+Click` for definitions with clickable `◀ Back`; `Alt+K` / clickable status-bar diagnostic pill / `F8` for LSP hover docs & diagnostic inspection) via built-in LSP (`ty` / `basedpyright` / `pyright` / `pylsp` / `uvx ty server` for Python, `rust-analyzer`, `gopls`, `typescript-language-server`, `clangd`, `lua-language-server`, `zls`, plus custom `lsp_servers` overrides in `~/.local/state/rexbench/settings.json` and an instant symbol fallback), plus background Python `ruff`/`ty` diagnostics.
- **Built-in floating modals**:
  - **Quick Open, `@` Symbols & Commands (`Cmd+Shift+O` / `Ctrl+P`)**: fuzzy file finder (`file.rs:42`), **`@symbol`** outline jump in the active file, external path browsing (`~/...`, `/...`, `../...`), `> commands`, live preview.
  - **Project Search (`Cmd+Shift+F`)**: powered by `rg` (with pure-Rust fallback), clickable file-extension, Match case, Whole word, and Regex pills, plus `in:` / `not:` / `dir:` filters.
  - **Built-in Git (`Cmd+Shift+G`)**: stage, unstage, discard (with confirmation), inspect live diffs, compare against **any branch or commit** (`Compare… ▾` / `b`), commit inline — plus a one-click `lazygit ↗` button if installed.
  - **File History** & **Help (`?` / `F1`)**.
- **Self-healing & lightweight**: per-pane Unix-socket IPC and a cross-platform self-healing guard (no `/proc`).

### Live Server & Integrated Terminal Tabs

![Rexbench built-in Live Server auto-reloading examples/live-demo.html alongside integrated terminal tabs](docs/live-server-demo.gif)

Try it on the included playground file — open [examples/live-demo.html](examples/live-demo.html) in Rexbench (make sure the workspace is trusted), click **`Live ↗`**, edit `--accent` or the headline, and save to watch your browser auto-reload (including over SSH from the Rex Mac app via `rex open`).

## Install

Requires Rex and `git`. Optional: `rg`, `lazygit`, and language servers (e.g. `ty`/`ruff`/`uvx`, `rust-analyzer`, `gopls`).

**Quick install (prebuilt binary — macOS arm64/x86_64 & Linux x86_64/arm64):**

```sh
curl -fsSL https://raw.githubusercontent.com/NeejWeej/rexbench/main/install.sh | sh
```

**Or build from source** (requires Rust / `cargo`):

```sh
git clone https://github.com/NeejWeej/rexbench.git
cd rexbench
./install.sh --from-source          # pass --clean to remove target/ afterwards
```

`install.sh` downloads the verified release binary for your OS/architecture (or builds from source as a fallback), installs `~/.local/bin/rexbench` and `~/.config/rex/rexbench-plugin.lua`, wires `require("rexbench").setup{}` into `~/.config/rex/init.lua` (with a backup), and runs `rex config reload`.

To upgrade later:

```sh
rexbench update                    # latest stable release
rexbench update --nightly --reload # latest rolling build off main (pre-release)
```

To uninstall:

```sh
./uninstall.sh          # remove binary & Rex plugin loader
./uninstall.sh --purge  # also delete ~/.local/state/rexbench
```

## Shortcuts & Commands

Almost everything is a clickable button in the sidebar or tab bar. Keyboard shortcuts (work anywhere once installed):

| Shortcut | Action |
|---|---|
| `Cmd+Shift+E` / `«` / `◧` | Collapse or expand the left file tree sidebar in **any** Rex tab |
| `Cmd+Shift+B` | Toggle non-destructive side-by-side workbench wrap/unwrap in **this** tab (or exit in-place mode) |
| `Cmd+Shift+J` | Float / minimize your wrapped terminal or coding agent drawer (`[● agent ▾]` pill in editor) |
| `Cmd+Shift+O` / `Ctrl+P` | Quick Open file (`name:42`, `~/path`), `@symbol` in current file, or `> command` |
| `Cmd+Shift+F` / `Ctrl+Shift+F` | Search text across the project (or `dir:~/other`) |
| `Cmd+Shift+G` / `Ctrl+G` | Built-in Git changes, diff & commit |
| `Ctrl+Cmd+←` / `Ctrl+Cmd+→` | Make sidebar narrower / wider |
| `Cmd+S` / `Cmd+Z` / `Shift+Cmd+Z` | Save / Undo / Redo inside Rexbench editors |
| `Option+←/→` (`Ctrl+←/→`) / `Option+Backspace/Del` | Jump or delete words (+ `Shift` to select; works in Find & Replace too) |
| `Option+↑/↓` / `Option+Shift+↑/↓` | Move or duplicate current line / selected lines up or down |
| `Cmd+←/→` (`Ctrl+A/E`) / `Option+A` / `Option+Click` | Smart line start/end, Select All, and click-to-extend selection *(see `⚙ → Keyboard & Rex Notes`)* |
| `Ctrl+F` / `Option+Cmd+F` (`Ctrl+H`) / `Ctrl+W` / `Ctrl+T` / `Ctrl+Shift+T` / `Cmd+/` / `Ctrl+D` | Editor Find / Find & Replace / Close file or embedded terminal tab (or `×`) / New embedded terminal tab / Reopen tab / Smart comment (works on blank lines too) / Duplicate *(Rex's native `Cmd+W/D/F/Shift+T` and wrapped terminal `Ctrl+W/T` are never shadowed)* |
| `⚙` pill / `> Settings` / `rexbench settings` | Open the interactive Settings tab (autosave, wrap, auto-close pairs, comment continuation, subword jump, trust & raw JSON) |
| `Alt+Z` / `Wrap` pill | Toggle soft word wrap in the editor |
| `Alt+]` / `Alt+[` (`F7` / `▲` `▼`) | Jump to next / previous git change in editor or Diff view |
| `Alt+K` / `F8` / diag badge | Inspect LSP hover docs & jump diagnostics |
| `F12` / Right-click / `Cmd` or `Ctrl+Click` | Go to definition (`Ctrl+B` or `◀ Back` returns) |

From any terminal inside Rex:
- `rexbench [DIR]` — wrap the current tab or open a workbench tab
- `rexbench FILE[:LINE[:COL]]` (or `rexbench open FILE`) — open any file (e.g. `rexbench ~/.ssh/config`) in an editor pane right above your terminal
- `rexbench live [FILE|stop]` — start/open (or stop) the built-in localhost Live Server
- `rexbench term-tab new` — open a new integrated terminal tab (keeps existing shells running in the background)
- `rexbench symbols` — open Quick Open straight into `@symbol` outline mode for the active file
- `rexbench doctor` — verify Rex CLI, Lua plugin wiring, `client.keymap` conflicts, and detected LSPs/tools
- `rexbench update [--nightly] [--reload]` — download and install the latest stable release, or pass `--nightly` for the rolling `main` pre-release (pass `--reload` to refresh open panes)
- `rexbench reload` — restart sidebar/editor panes on a new binary without touching your terminal
- `rexbench compare` — open the branch/commit picker to compare working tree against any ref
- `rexbench whereami` — tells scripts/agents whether they're inside a Rexbench tab

For scripts outside or inside Rex, [read-only JSON inspection](docs/INSPECT.md)
provides `rexbench --inspect-json changes`, `diff PATH`, `list [DIR]` and
`read PATH` in an already trusted Git checkout.

### Custom LSP servers

Add or override any language server by file extension in `~/.local/state/rexbench/settings.json`:

```json
{
  "lsp_servers": {
    "py": ["basedpyright-langserver", "--stdio"],
    "rb": ["solargraph", "stdio"]
  }
}
```

### Horizontal scrolling tip on macOS Rex

If two-finger sideways scrolling inside wide files triggers Rex's native sidebar gesture, either:
- Set **Rex → Settings → Interface → Window → Sidebar Swipe Gesture** to **`Option-Swipe`** (or **`Off`**), **or**
- Enable **Rex → Settings → General → Remote Control** so Rexbench automatically pauses Rex's sidebar swipe while an editor pane is focused and restores it when you return to a terminal.

## Status

Verified on both **Linux (x86_64/arm64)** and **macOS (Apple Silicon `Rex Server.app` + Rex Mac App)**. Feedback and PRs for Intel macOS, SSH hosts, and additional LSPs are welcome.

## Development & Tests

```sh
cargo test --offline
cargo build --release --offline
```

See [docs/HISTORY.md](docs/HISTORY.md) for architecture notes and release history, and [AGENTS.md](AGENTS.md) for contributor guidelines.

## License

[MIT](LICENSE)
