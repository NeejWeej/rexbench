# Rexbench

A fast, mouse-first VS Code/IntelliJ-style workbench and plugin for Rex, built
as a **single compiled Rust binary** (`rexbench`) plus a native Rex Lua plugin
(`lua/rexbench.lua`). Read [README.md](README.md) and the latest sections of
[docs/HISTORY.md](docs/HISTORY.md) before changing anything, and add a short
entry to HISTORY.md for each change: what, why, how it was verified, and what
is untested.

The usual setup is working on Rexbench from inside Rex: **start by running
`rexbench whereami`**. It exits 0 inside a workbench and prints the tab ID:
that tab is the user's, so never close it or restart its panes for a test.
Test changes in a separate temporary tab using a temporary `REXBENCH_STATE`.

## Who it's for

- Dead simple, beautiful, and hard to break. Prefer clickable pills/buttons with
  hover tooltips over memorized shortcuts.
- Zero modal confusion: single-click to open/expand, autosave with plain-English
  `"✓ Saved HH:MM:SS"` / `"● NOT SAVED YET"` status, automatic File History
  snapshots, and one-click recovery.
- Lean & fast: keep `Cargo.toml` minimal (~7 direct crates, no `tokio`, no
  heavy UI frameworks), `[profile.dev] debug = 0`, release binary < 4 MB,
  runtime RSS < 15 MB per pane.
- Unified live theme: query Rex via OSC 10/11 + CSI `?997` so every pane adapts
  smoothly to both light and dark Rex themes.

## Map

- `Cargo.toml`: anti-bloat Rust build profiles + 7 minimal direct crates.
- `src/main.rs`: CLI entry point (`new`, `open`, `palette`, `grep`, `git`,
  `split`, `term`, `fix`, `history`, `def`, `back`, `whereami`, `_sidebar`,
  `_editor`, `_palette`, `_search`, `_git`, `_history`, `_help`, `_guard`).
- `src/term.rs`: raw termios, `SIGWINCH`, synchronized output, SGR mouse
  (click/drag/hover/wheel), Kitty keyboard + legacy parser, OSC 10/11 + 997
  theme sync, OSC 52 + system clipboard.
- `src/theme.rs`: live light/dark palette blended from Rex bg/fg, Nerd Font
  icons, `RowBuf` renderer.
- `src/ipc.rs`: per-pane Unix domain socket JSON IPC (`$TMPDIR/rexbench-*.sock`)
  and `~/.local/state/rexbench` state helpers.
- `src/rex.rs`: Rex CLI/API wrapper (`session.view`, `new_split`, `new_layer`,
  `set_layer_state`, `terminal_cwd`). Labels panes `rb-*`.
- `src/sidebar.rs`: single sleek `rb-files` pane (clickable toolbar + All/Changed/
  `vs main` pills + collapsible git-colored tree + terminal/editor following).
- `src/editor.rs`: unified `rb-editor` pane (`ropey` buffer, tabs with `×`/Back/
  Preview/Diff/Split pills, autosave, live git gutter, Markdown preview, Kitty
  inline images, async Python diagnostics, LSP go-to-definition).
- `src/modals.rs`: floating modals (Quick Open, Project Search with clickable
  filters, built-in Git stage/diff/commit + `lazygit`, File History, Help).
- `src/guard.rs`: cross-platform per-tab guard (no `/proc`; tracks focus,
  adopts split shells, heals closed sidebar/editor, deduplicates Undo Close).
- `src/git.rs`, `src/syntax.rs`, `src/fuzzy.rs`, `src/markdown.rs`,
  `src/image.rs`, `src/history.rs`, `src/lsp.rs`: core engines.
- `lua/rexbench.lua`: native Rex actions (`Cmd+Shift+E/O/F/G`, sidebar resize)
  and Kitty-protocol `Cmd+S/Z/F/W///D` forwarding into focused `rb-editor` panes.
- `install.sh` / `uninstall.sh`: builds release binary, installs to
  `~/.local/bin/rexbench`, configures `~/.config/rex/init.lua`, reloads Rex.

## Testing rules

- Validate with `cargo test --offline`, `cargo build --release --offline`, and
  `sh -n install.sh uninstall.sh`.
- Drive real Rex in a **temporary** tab on a scratch git repo with an isolated
  `REXBENCH_STATE=/tmp/...` so the user's tab and state are untouched.
- Measure release binary size (`ls -lh target/release/rexbench`) and live RSS
  (`ps -eww -o pid,rss,args`) after major changes.
- Always state plainly what was tested (unit tests, headless Rex E2E, synthetic
  SGR mouse) and what is untested (real macOS client clicks/Cmd presses, macOS
  Rex server, SSH hosts).

## Publishing

Keep the repo free of personal paths, hosts, session IDs, credentials, and
usernames. MIT licensed (`LICENSE`).
