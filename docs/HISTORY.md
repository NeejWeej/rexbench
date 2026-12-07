# History

Architectural decisions, major milestones, and verification notes for Rexbench.

## v1 Prototype (2026-12-04)

Initial proof-of-concept workbench for Rex built as a shell/Python wrapper
combining `yazi`, `micro`, `fzf`, `rg`, `glow`, and `lazygit` with a detached
per-tab guard (`guard.py`) and `rexbench whereami` detection. Validated the
core UX model (mouse-first buttons, single-click tree, autosave, File History,
Go-to-Definition with a visible Back button, self-healing layout), while
exposing the limits of gluing external TUIs together (mismatched themes,
keystroke-based IPC, Linux-only `/proc` guard, and heavy runtime dependencies).

## v2.0: Single-binary Rust rewrite & native Rex plugin (2026-12-06)

Rebuilt Rexbench from scratch as a single compiled Rust binary (`rexbench`)
with minimal dependencies (`libc`, `serde`, `serde_json`, `ropey`, `similar`,
`pulldown-cmark`, `unicode-width`) plus a native Rex Lua plugin
(`lua/rexbench.lua`), `install.sh`, `uninstall.sh`, and MIT `LICENSE`:

- **Unified live light/dark UI (`src/term.rs`, `src/theme.rs`)**: queries Rex
  terminal colors via OSC 10/11 + CSI `?997`, uses synchronized output
  (`?2026h/l`), SGR mouse, Kitty keyboard protocol, and OSC 52 clipboard.
- **Unified Editor & Viewer (`src/editor.rs`, `src/syntax.rs`, `src/markdown.rs`,
  `src/image.rs`, `src/history.rs`, `src/lsp.rs`)**: Ropey buffer, built-in
  syntax highlighting (20+ languages), 1 s autosave, File History snapshots,
  Myers git gutter, native `pulldown-cmark` Markdown preview, Kitty graphics
  inline images, side-by-side splits, and LSP JSON-RPC Go-to-Definition.
- **Built-in floating modals (`src/modals.rs`)**: Quick Open & Commands,
  Project Search (`rg` + pure-Rust fallback, extension/case/word/regex pills,
  `in:`/`not:`), built-in Git stage/unstage/discard/diff/commit (+ `lazygit`),
  File History restore, and Help.
- **Native Rex integration (`lua/rexbench.lua`, `src/guard.rs`, `src/ipc.rs`)**:
  Lua callback keybindings (`client.key.forward`) for Rex Mac App 1.0+,
  in-place tab wrap/unwrap (`Cmd+Shift+B`) and live pane reload (`rexbench reload`)
  that preserve running terminal sessions, per-pane Unix-socket IPC, and a
  cross-platform self-healing guard with zero `/proc` dependencies.
- **Rendering & scroll hardening**:
  - Hardware `DECSTBM` scroll regions (`ScreenDiff::scroll_region`), BCE
    (`\x1b[K`) row padding, single-syscall synchronized frame writes, per-line
    syntax caching (`syn_cache`), async background git & linter loading, and
    disabled `1003h` mouse-move tracking in editor & sidebar.
  - Hardened split-ESC parsing (`parse_events_opts`), live `TermSize::query`
    ioctl checks, idle-only OSC theme polling, clickable/draggable right
    vertical and bottom horizontal scrollbars (`Shift+wheel` horizontal scroll),
    and automatic `client.setting.interface.window.sidebar_swipe` pause while
    editing when Rex Remote Control is enabled.
- **Compare against any branch or commit**:
  - Added `list_compare_refs`, `diff_stat`, `GitStatus::load_against`,
    standalone `rexbench compare` modal, and inline searchable branch/commit
    picker inside the Git modal.

## v2.1: Daily-driver editing, Accordion Sidebar, Workspace Trust & Extensible LSP (2026-12-06)

- **Editor upgrades (`src/syntax.rs`, `src/git.rs`, `src/editor.rs`)**:
  - Stateful multiline syntax highlighting (`LexState` for nested block
    comments, triple-quoted strings, template literals, HTML/Lua comments).
  - Inline Find & Replace (`Cmd+F` / `Cmd+H` with live match counter, `Aa`,
    `Replace`, and single-undo `Replace All`).
  - Soft Word Wrap (`Wrap` pill / `Alt+Z`, persisted in `settings.json`, with
    `↪` continuation gutters and exact wrapped click/drag mapping).
  - Clickable Git Gutter Hunk Peek (`▎`/`▁`) with one-click `↺ Revert hunk`
    (undoable via `Cmd+Z`) and `Copy old`.
- **Accordion Sidebar & Workspace Trust (`src/sidebar.rs`, `src/ipc.rs`, `src/modals.rs`)**:
  - Redesigned the sidebar with a clean 1-row top bar, plain-English footer
    (`+ New`, `History`, `+ Shell` / `Restore Shell`, `Help`), and 3 collapsible
    workspace-scoped sections: `CHANGED` (flat changed-files list + `Compare ▾`),
    `FILES` (compact single-child folder folding `a/b/c`), and `COMMITS`
    (click any commit to compare), plus full vertical & horizontal scrolling
    and safe inline `+File` / `+Dir` / `Rename` / `Del` operations.
  - Added VS Code-style Workspace Trust (`trusted_workspaces` in `settings.json`
    with live `IpcMsg::TrustWorkspace` sync): untrusted folders run in
    Restricted Mode (LSP/linters paused until you click `Trust`), and files
    opened outside the workspace root open read-only with an `Unlock Edit` pill.
  - Added intentional external path browsing in Quick Open (`~/...`, `/...`,
    `../...`) and `dir:<path>` in Project Search.
- **LSP warmup & extensibility (`src/lsp.rs`, `src/ipc.rs`, `src/editor.rs`)**:
  - Background LSP warmup on trusted workspace open/trust, server-initiated
    JSON-RPC replies, immediate EOF fail-fast, live `LSP: <server>` / `Def ✓`
    status badge, `.venv/bin` priority lookup, built-in auto-detection
    (Python `ty`/`basedpyright`/`pyright`/`pylsp`/`uvx`, Rust, Go, JS/TS,
    C/C++, Lua, Zig), user-extensible `lsp_servers` map in `settings.json`, and
    extension-filtered symbol-definition fallback.

### Verification summary (v2.1)

- `cargo test --offline`: 20/20 unit tests passing.
- `cargo build --release --offline`: 0 warnings.
- `sh -n install.sh uninstall.sh` and `rex config check`: 0 warnings.
- Headless Rex E2E tests in isolated temporary tabs (`REXBENCH_STATE=/tmp/...`):
  verified workbench wrap/reload/unwrap, accordion sidebar, DECSTBM vertical
  scrolling, bottom horizontal scrollbar, GitLens compare modal & inline commit
  compare, Find & Replace, Soft Word Wrap, Hunk Peek/Revert, Sidebar file ops,
  Workspace Trust, external read-only guard, `dir:` external search, and live
  Python `LSP: ty` semantic Go-to-Definition across files.
- Untested: macOS Rex server, SSH hosts, and physical macOS client gestures/keys
  outside the development host.

## v2.1.1: Live animated README demo (2026-12-06)

- Added `docs/demo.svg` (~72 KB animated vector SVG) captured directly from live
  Rexbench panes running on the `rexbench` repository itself in an isolated
  temporary Rex tab (`com.superlogical.terminal.format`), showcasing:
  1. Accordion sidebar (`CHANGED` / `FILES` / `COMMITS`), syntax-highlighted
     editor (`src/git.rs`), and integrated shell (`cargo test --offline -q`).
  2. Inline Find & Replace (`Cmd+H`) with live match count and replace pills.
  3. Floating Project Search modal (`Cmd+Shift+F`) with ripgrep results and
     live code preview.
  4. Native Markdown preview (`README.md`) inside the same tabbed editor pane.
- Replaced Nerd Font PUA glyphs with universal 1-cell Unicode symbols (keeping
  exact per-language RGB colors) so GitHub renders crisply without requiring a
  local Nerd Font. Embedded at the top of `README.md`.
- Verified: valid XML (`xml.etree.ElementTree`), zero remaining PUA glyphs,
  zero personal paths/names/IDs; untested visually on GitHub's live markdown
  renderer until viewed in browser.

## v2.1.2: Active-file sidebar sync & clickable `Follow` toggle (2026-12-06)

- **Root cause fixed (`src/sidebar.rs`)**: `rb-editor` was sending
  `IpcMsg::Reveal { path }` on tab open/switch, but `rb-files`'s IPC match loop
  only handled `IpcMsg::Notify` and silently ignored `Reveal`, so switching
  editor tabs never updated the sidebar highlight.
- **Active-file highlight + `Follow` toggle (`src/sidebar.rs`, `src/editor.rs`, `src/guard.rs`)**:
  - Handled `IpcMsg::Reveal` in `rb-files` (with path canonicalization and empty
    path clear when closing the last tab), initialized `active_file` on sidebar
    startup/reload from the focused editor's saved file, and synced sidebar
    highlight in `guard.rs` when switching focus between split editor panes.
  - Added a clickable **`● Follow`** / **`Follow`** pill right on the `FILES`
    section header (also `f` in sidebar, persisted in `settings.json` as
    `follow_file`): when **ON**, switching files highlights, auto-expands parent
    folders, and scrolls to the active file; when **OFF**, the folder tree stays
    put while still subtly marking the active file (`▎` + tint) if visible.
- **Verified**: `cargo test --offline` (21/21 passing, including new
  `test_reveal_path_respects_follow_toggle`), `cargo build --release --offline`
  (0 warnings), `sh -n install.sh uninstall.sh`, and headless Rex E2E in an
  isolated temp tab (`REXBENCH_STATE=/tmp/...`) verifying `lsp.rs` auto-reveal,
  synthetic SGR click toggle OFF (`settings.json` persistence + folder stays
  collapsed on `lua/rexbench.lua`), and toggle back ON (instant reveal).
- **Untested**: physical macOS clicks and live split-pane focus switching on a
  macOS Rex client.

## CI, multi-arch release builds & prebuilt installer (2026-12-06)

- Added `.github/workflows/ci.yml` running `sh -n install.sh uninstall.sh`,
  `cargo test --locked`, and `cargo build --release --locked` on `ubuntu-latest`,
  `ubuntu-24.04-arm`, and `macos-latest` for every PR and `main` push.
- Added `.github/workflows/release.yml` building release tarballs +
  `SHA256SUMS.txt` on `v*` tags for `aarch64-apple-darwin`,
  `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, and
  `aarch64-unknown-linux-gnu` and publishing them to the GitHub Release.
- Updated `install.sh` (and `uninstall.sh`) to download and SHA256-verify
  prebuilt release tarballs (supporting standalone `curl ... | sh` installs,
  `--version`, `--from-source`, and automatic local source fallback), copying
  `lua/rexbench.lua` into `~/.config/rex/rexbench-plugin.lua` so the Rex plugin
  does not depend on keeping a cloned directory.
- Verified locally: `sh -n install.sh uninstall.sh`, `./install.sh --help`,
  isolated `--from-source` install & `uninstall.sh` round-trip in `/tmp`, and
  `cargo test --offline --locked`. Untested until PR CI completes: GitHub Actions
  macOS & Linux arm64 runners and live prebuilt download once a tagged release
  publishes tarballs.

## v2.1.2: Reopen closed tabs (`Cmd+Shift+T` & `↺ Reopen`) + macOS Homebrew PATH (2026-12-06)

- Added a 25-entry LIFO `closed_tabs` history stack to `src/editor.rs` capturing
  closed tab path, cursor row/col, scroll offset, and view mode (`Edit`, `Diff`,
  `MarkdownPreview`) while excluding intentional tab pop-outs (`◫`).
- Wired **`Cmd+Shift+T` / `Ctrl+Shift+T`** in `src/editor.rs` and forwarded
  `shift+cmd+t` into focused `rb-editor` panes in `lua/rexbench.lua` (leaving
  Rex's native Undo Close untouched in all other panes).
- Added clickable **`↺ Reopen`** pills in both the editor tab bar (compact `↺`
  on narrow panes) and prominently on the empty welcome screen (`↺ Reopen <file>`)
  when the last tab is closed, plus status hint and `Help` modal / `README.md`
  shortcut entry.
- Added `/opt/homebrew/bin:/usr/local/bin` to `full_path()` in
  `lua/rexbench.lua` so macOS GUI-launched Rex servers find Homebrew binaries
  (`rex`, `git`, `rg`, `lazygit`, LSPs) cleanly, and bumped `Cargo.toml` to
  `2.1.2`.
- Verified: `cargo test --offline --locked` (22/22 passing, including
  `test_reopen_closed_tab_restores_cursor_and_scroll`),
  `cargo build --release --offline`, `sh -n install.sh uninstall.sh`, and
  headless Rex E2E in an isolated temp tab (`Cmd+W` -> welcome `↺ Reopen` click
  -> `Cmd+Shift+T` restoring cursor/line). Untested: physical macOS client
  `Cmd+Shift+T` keypresses.

## Direct file argument (`rexbench FILE`), `rexbench update`, and `--version` (2026-12-06)

- Routed positional file arguments (`rexbench ~/.ssh/config`, `rexbench file.rs:42`)
  directly to `cmd_open` (while keeping `rexbench DIR` opening a workbench tab
  and preserving external-file `Unlock Edit` safety), plus tilde expansion for
  quoted `~/...` paths and clean error reporting for unknown `-` flags.
- Added `rexbench update` / `rexbench upgrade` (downloads & runs the latest
  prebuilt installer via `curl`/`wget`, forwarding extra flags like `--version`)
  and `rexbench --version` / `-V`.
- Verified: `cargo test --offline --locked` (23/23 passing, including
  `test_expand_tilde_and_target_routing`), `cargo build --release --offline`,
  `rexbench --version`, and `sh -n install.sh uninstall.sh`. Untested on macOS
  physical hardware (validated via GitHub Actions CI).

## v2.1.3: macOS `Rex Server.app` binary resolution for Lua shortcuts (2026-12-06)

- **Root cause fixed**: On macOS, the local Rex server bundles `rex` inside
  `~/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex`
  (with spaces), which wasn't in `lua/rexbench.lua`'s `full_path()` or Rust's
  `Command::new("rex")` lookup. As a result, Lua shortcuts spawning `rexbench`
  via `rex.exec.start` (`Cmd+Shift+B`, `Cmd+Shift+F`, `Cmd+Shift+O`,
  `Cmd+Shift+G`) silently failed to find `rex`.
- **3-layer fix (`src/rex.rs`, `src/guard.rs`, `src/sidebar.rs`, `src/main.rs`,
  `lua/rexbench.lua`, `install.sh`)**:
  - Added cached `rex_bin()` / `rex_cmd()` in `src/rex.rs` checking
    `REXBENCH_REX_BIN`, `PATH`, macOS `Rex Server.app` & `Rex.app` bundles,
    `~/.local/bin`, and Homebrew, and routed all `rex` invocations through it.
  - Added `M.rex_bin`, macOS `Rex Server.app` / `Rex.app` dirs in `full_path()`,
    and `exec_env()` (passing `HOME`, `TMPDIR`, `REX_SESSION`, and
    `REXBENCH_REX_BIN`) in `lua/rexbench.lua`.
  - Updated `install.sh` to record `rb.rex_bin = "$(command -v rex)"` in
    `~/.config/rex/rexbench.lua`.
  - Bumped `Cargo.toml` to `2.1.3` (also ships PR #4's `rexbench FILE`,
    `rexbench update`, and `--version`).
- **Verified**: `cargo test --offline`, `cargo build --release --offline`,
  `sh -n install.sh uninstall.sh`, isolated `install.sh` check verifying
  `rb.rex_bin` written cleanly, and `rex config check` (0 warnings). Untested
  on physical MacBook hardware until user updates to `v2.1.3`.

## Full cursor & mouse editing for Search, Quick Open, Compare, Git & Find/Replace (2026-12-06)

- Added `LineInput` in `src/theme.rs` with zero-jitter cursor highlighting,
  horizontal viewport scrolling, `←`/`→`, `Option/Ctrl+←/→` word jump,
  `Home`/`End`/`Ctrl+A`/`Ctrl+E`, `Delete`, `Option/Ctrl+Backspace`, `Ctrl+W`/`U`/`K`,
  `Cmd+A` select all, `Shift+←/→` selection, paste at cursor, and full mouse
  interaction (click to position cursor, drag to select, double-click word,
  triple-click select all).
- Wired `LineInput` into Project Search (`Cmd+Shift+F`), Quick Open
  (`Cmd+Shift+O`), Compare ref picker, Git Commit input (`Cmd+Shift+G`), and
  Editor inline Find & Replace (`Cmd+F` / `Cmd+H`).
- **Performance**: moving the cursor or clicking/selecting inside inputs never
  re-runs `rg`, fuzzy filtering, or `find_next()`; added `ScreenDiff` row
  diffing and preview / `diff_stat` caching to Search, Quick Open, and Compare
  so cursor edits only transmit the single modified input row with zero disk I/O.
- **Verified**: `cargo test --offline --locked` (24/24 passing, including
  `test_line_input_cursor_selection_and_mouse`), `cargo build --release --offline`,
  `sh -n install.sh uninstall.sh`, and headless Rex E2E testing keyboard arrows
  and mouse click/drag-replace inside live `rb-search`. Untested: physical
  macOS client mouse drags.

## Context-aware Rex shortcut delegation — stop shadowing native Rex & macOS keys (2026-12-06)

- **Root cause fixed (`lua/rexbench.lua`)**: Per Rex's `client.keymap` spec,
  keys bound via `rex.bind(key, fn)` (`client.key.forward`) permanently shadow
  default Rex client bindings beneath them even when `fn` returns `false`. That
  caused `Cmd+W`, `Cmd+D`, `Cmd+F`, and `Cmd+Shift+T` to stop triggering native
  Rex actions (`client.close`, `pane.split.right`, `client.find.open`,
  `session.undo_close`) in normal terminal panes outside `rb-editor`.
- **Fix (`lua/rexbench.lua`, `README.md`)**:
  - Audited all 19 Rexbench bindings against Rex macOS defaults and macOS
    system shortcuts.
  - Switched `cmd+w`, `shift+cmd+t`, `cmd+f`, and `cmd+d` to `rex.action`
    bindings that forward to `rb-editor` when focused there and call
    `rex.client.queue(...)` (`client.close`, `session.undo_close`,
    `client.find.open`, `pane.split.right`) everywhere else.
  - Removed global `cmd+h` (restores macOS Hide Rex; `Option+Cmd+F` and
    `Ctrl+H` handle Find & Replace) and global `alt+z` (restores macOS
    `Option+Z` text input in terminals; `Wrap` pill and terminal `Alt+Z` handle
    word wrap).
- **Verified**: `rex config check` (0 warnings), live `client.action` RPC call
  on a non-editor terminal block confirming `client_actions: [{"action":
  "client.close"}]` (and `pane.split.right`, `client.find.open`,
  `session.undo_close`), plus `cargo test --offline --locked` (24/24) and
  `sh -n install.sh uninstall.sh`. Untested: physical MacBook `Cmd+W` press in
  the Rex Mac app until updated.

## v2.1.6: Stop binding native Rex shortcuts (`Cmd+W`, `Cmd+D`, `Cmd+F`, `Cmd+Shift+T`) (2026-12-06)

- **Root cause**: User testing on Rex Mac App confirmed `rex.bind(key, "action_name")`
  does not fire on keypress in Rex Mac App 1.0.x (while `rex.bind(key, fn)`
  permanently shadows built-in Rex bindings underneath it).
- **Fix (`lua/rexbench.lua`, `README.md`, `src/modals.rs`, `src/editor.rs`)**:
  - Removed `cmd+w`, `shift+cmd+t`, `cmd+f`, and `cmd+d` bindings from
    `lua/rexbench.lua` completely so Rex Mac App retains 100% native control of
    Close, Undo Close, Terminal Find, and Split Right everywhere.
  - Kept only non-conflicting editor bindings (`cmd+s`, `cmd+z`, `shift+cmd+z`,
    `alt+cmd+f`, `cmd+/`) and global Rexbench bindings (`cmd+shift+e/b/o/f/g`,
    `ctrl+shift+f`, `ctrl+cmd+←/→`).
  - Updated Help/toast hints to `Ctrl+W` / `×`, `Ctrl+Shift+T` / `↺ Reopen`,
    `Ctrl+F` / `Option+Cmd+F` (`Ctrl+H`), and bumped `Cargo.toml` to `2.1.6`.
- **Verified**: `cargo test --offline` (24/24), `rex config check` (13 bindings,
  0 warnings), `client.keymap` confirms `cmd+w`/`cmd+d`/`cmd+f`/`shift+cmd+t`
  are completely absent from Rexbench's bindings.

## v2.2.0: `rexbench doctor`, `@symbol` Quick Open, LSP Hover/Diagnostic Peek, Hunk Navigation & Modular Modals (2026-12-07)

- **Environment & keymap health check (`src/doctor.rs`, `src/main.rs`)**:
  - Added `rexbench doctor` to inspect binary version/state, resolved `rex` CLI
    (`rex version`), live Rex server status, `init.lua`/`rexbench-plugin.lua`
    wiring, `client.keymap` diagnostics and native-shortcut conflict audit
    (verifying `cmd+w`/`cmd+d`/`cmd+f`/`shift+cmd+t`/`cmd+h`/`alt+z` are never
    shadowed), plus `git`, `rg`, `lazygit`, and detected language servers.
- **Smarter updates & macOS install (`install.sh`, `src/main.rs`)**:
  - `install.sh` now resolves `rex` inside macOS `Rex Server.app`/`Rex.app`
    bundles even when `rex` is not on `PATH`, hashes `rexbench-plugin.lua`
    before/after update, and prints a restart (`Cmd+Q`) heads-up whenever Lua
    keybindings changed.
  - Added `rexbench update --reload` to refresh open workbench panes with the
    newly installed binary automatically.
- **Go to Symbol (`@` in Quick Open) & pure-Rust symbol extractor (`src/lsp.rs`, `src/modals/palette.rs`, `src/main.rs`)**:
  - Added `extract_file_symbols` (Rust, Python, JS/TS, Go, Lua, Zig, C/C++,
    Shell, TOML, Markdown headings) and wired `@symbol` filtering + live
    highlighted code preview directly into Quick Open (`Cmd+Shift+O` / `Ctrl+P`,
    `> Go to symbol in current file (@)`, and `rexbench symbols`).
- **LSP Hover & Diagnostic Inspection Peek (`src/lsp.rs`, `src/editor.rs`)**:
  - Added `LspClient::hover` (`textDocument/hover` + `parse_hover_value`) and
    docked `InfoPeek` overlay triggered via `Alt+K`, clicking the clickable
    status-bar diagnostic count badge (`✗ N ⚠ M`), clicking diagnostic gutter
    lines, or jumping between diagnostics with `F8` / `Shift+F8` (with clickable
    `▲ Prev` / `▼ Next` / `×` pills and symbol-definition fallback when no LSP
    is attached).
- **Next/Prev Git Hunk navigation & block indent polish (`src/git.rs`, `src/editor.rs`)**:
  - Added `list_hunks`, `Alt+]` / `Alt+[` (`F7` / `Shift+F7`), and clickable
    `▲` / `▼` pills in both the editor tab bar and inline Hunk Peek (working in
    both Edit and Diff views).
  - Polished multi-line `Tab` / `Shift+Tab` block indent/unindent to preserve
    selection anchor + cursor columns cleanly and exclude trailing column-0
    lines.
- **Maintainability (`src/modals/`)**:
  - Split monolithic `src/modals.rs` (2,417 lines) into `src/modals/{mod,palette,search,git,history,help}.rs`
    and updated `README.md` and Help modal.
- **Verified**: `cargo test --offline` (27/27 passing, 0 warnings),
  `cargo build --release --offline` (1.9 MB binary), `sh -n install.sh uninstall.sh`,
  and live headless Rex E2E in isolated temporary tabs (`REXBENCH_STATE=/tmp/...`)
  verifying `rexbench doctor` (0 diagnostics, 0 native conflicts), live
  `rb-editor` RSS (4.2 MB), `Alt+]` / `F7` / synthetic SGR mouse `▲` hunk
  navigation, `Alt+K` info peek, and `@symbol` Quick Open outline & fuzzy
  filtering.
- **Untested**: physical macOS `Rex Server.app` client clicks/Cmd presses on
  v2.2.0 until released and updated on macOS, and SSH remote hosts.
