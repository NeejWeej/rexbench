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

## Built-in Live Server & Integrated Terminal Tabs (2026-12-07)

- **Hardened Built-in Live Server (`src/liveserver.rs`, `src/editor.rs`, `src/main.rs`, `src/rex.rs`, `src/modals/{palette,help}.rs`)**:
  - Added a zero-dependency (`std::net::TcpListener` only) localhost Live Server
    bound strictly to `127.0.0.1:0` with automatic browser reload on save and
    file-mtime changes (`/__rexbench_reload`), triggered via the clickable
    `Live ↗` pill on `.html`/`.htm`/`.svg` tabs (`● :PORT ↗` + `■ Stop` when
    running), Command Palette (`> Live Server`), or `rexbench live [FILE|stop]`.
  - Uses `rex open -C <client> -- <url>` (auto-resolving the block's owning /
    desktop Rex app client so multi-device sessions like macOS + iPad never fail
    as ambiguous) so Rex automatically forwards localhost over SSH to remote
    macOS clients while keeping both ends loopback-only. Also renders a
    clickable underlined `↗ http://127.0.0.1:PORT` link in the editor status bar
    and surfaces any `rex open` error instead of failing silently. Shuts down
    immediately, releases the port, and auto-closes any matching Rex port
    forwards (`rex forward close`) on Stop or when `rb-editor` exits.
  - Security hardening (verified via an adversarial security audit): Workspace
    Trust gated; `GET`/`HEAD` only; strict RFC 9110/9112 header parsing;
    loopback `Host` validation (SSH-forward port compatible); `Origin` must
    match `http://<Host>`; `Sec-Fetch-Site` allowlisted (`same-origin`/`none`);
    `Cross-Origin-Resource-Policy: same-origin` (no `CORS: *`); canonicalized
    workspace root jail blocking `..`, symlinks escaping root, dotfiles
    (`.env`, `.git`), and key/secret files; `O_NOFOLLOW | O_NONBLOCK` +
    `fstat` checks against TOCTOU/FIFO hangs; bounded concurrency (32) and
    total header deadline (anti-Slowloris).
- **True Embedded PTY Integrated Terminal Tabs & Scrollable VS Code Tab Bar (`src/vterm.rs`, `src/editor.rs`, `src/sidebar.rs`, `src/guard.rs`, `src/main.rs`, `lua/rexbench.lua`)**:
  - Replaced Rex `detach_block`/`move_block` swapping with a zero-dependency
    embedded POSIX PTY + VT100/xterm-256color/truecolor terminal emulator
    (`src/vterm.rs`: `posix_openpt` + async-signal-safe `CommandExt::pre_exec`,
    4,000-line scrollback, alternate screen `?1049h`, UTF-8 wide chars, SGR
    256/truecolor, OSC 0/2 live titles, OSC 8 links, OSC 10/11 theme sync,
    OSC 52 clipboard, DSR/DA1 replies, bracketed paste, child TUI mouse,
    click+drag copy, and clean `SIGHUP` + reap on close).
  - Unified files and embedded terminals into one normal VS Code Row 0 tab bar
    (`tab_order: Vec<UnifiedTab>`) with `◀`/`▶` + mouse-wheel horizontal
    scrolling (`tab_follow_active`) and lean right-side pills (moving `Wrap`,
    `Diff`, `▲`/`▼`, `◫`, `↺` to the status bar) so 3-4+ tabs stay visible
    simultaneously even on narrow 68-column iPad panes and active tabs are
    never clipped off.
  - Switching between files and terminals is 0ms in-memory (tab bar stays
    visible at all times, zero Rex layout mutations), `Ctrl+T`/`+` opens a new
    terminal tab, `Ctrl+W`/`×` closes the active tab, and **`⬓`** toggles a
    0ms VS Code-style bottom split terminal with a smooth 60fps draggable
    divider right inside `rb-editor`. `rexbench new` opens a clean 2-pane
    (`rb-files` | `rb-editor`) workbench with an initial `❯ shell` tab ready.
  - **VS Code-style Inline Sidebar Find & Search + SIGHUP-Proof Modals (`src/sidebar.rs`, `src/modals/{mod,search,palette}.rs`, `src/editor.rs`, `src/theme.rs`, `src/rex.rs`)**:
    - Clicking **`Find`** in `rb-files` now toggles a live inline fuzzy file
      finder directly inside the left sidebar (`file:line` jump, glowing
      hardware cursor, 1-click open into `rb-editor`, zero floating-layer focus
      issues on iPad).
    - Clicking **`Search`** in `rb-files` toggles a live VS Code-style inline
      search panel directly in the left sidebar (background `rg` + pure-Rust
      fallback, `Aa`/`ab`/`.*` pills, 1-tap `.ext` file-type filter strip,
      collapsible `▾`/`▸` file groups, 1-click jump to `file:line:col`, `Esc`/
      `×` to return to Explorer).
    - Fixed a `SIGHUP` race in `modals/mod.rs::spawn_self` (`setsid()` in
      `pre_exec` + direct in-process `open_file_from_modal` Unix-socket IPC)
      where closing `rb-palette`/`rb-search` could kill the spawned `open`
      command before opening the file, and restricted `palette.rs` row clicks
      to the left list column so tapping the preview pane never closes it.
    - Exposed `LineInput::cursor_screen_offset`, enabled Rex's real glowing
      hardware bar cursor (`\x1b[5 q\x1b[?25h`) across inline sidebar Search,
      floating Project Search (`Cmd+Shift+F`), Quick Open (`Cmd+Shift+O`), and
      editor Find & Replace (`Ctrl+F`/`Ctrl+H`), and explicitly called
      `focus_block` after `new_float`/`set_layer_state("normal")` so floating
      modals immediately receive keyboard focus.
    - Split top-bar vs bottom-split terminal actions (`TermNew`/`TermSelect`
      open in the top pane even during split; `SplitTermNew`/`SplitTermSelect`
      target the bottom split), added iPad-friendly `▲`/`▼` resize pills and
      swipe-on-divider resizing, and added a visible `Welcome` tab on Row 0
      when `rb-editor` starts empty (e.g. `Cmd+Shift+B`).
  - **VS Code-style Inline Sidebar Git, `⤢ Full` Modal, & Formatted Syntax-Highlighted Git Diff (`src/sidebar.rs`, `src/editor.rs`, `src/modals/git.rs`)**:
    - Clicking **`Git`** in `rb-files` now toggles a live inline Source Control
      panel right in the left sidebar: Commit message box (click or `c` for
      glowing cursor, `Enter` to commit, `Esc` to unfocus), `Commit` / `+All` /
      **`⤢ Full`** (opens the full-screen `rb-git` overlay) / `×` pills, branch
      summary, and collapsible `STAGED` / `CHANGES` file sections with 1-click
      `+`/`-` stage/unstage pills (`Space` via keyboard).
    - Pressing `Enter` or clicking any file in either the inline sidebar `Git`
      panel or the full-screen `rb-git` modal (`e` opens normal Edit mode) now
      opens the file in `rb-editor` in a formatted Git Diff view: summary header
      (`⎇ file  +adds -dels  vs base`), clean `── Line N · ctx ──` hunk
      separators, dual-column old/new line-number gutters, and full syntax
      highlighting painted over add/delete diff backgrounds, with automatic
      fallback from unstaged -> staged -> synthesized `+` diff for untracked
      new files.
    - Fixed `rb-files` passing `kitty_kbd = false` to `RawTerminal::enter`
      while parsing with `kitty_kbd = true` (which swallowed bare `\x1b` Esc
      presses) and added a 30ms lone-`\x1b` flush in both `rb-files` and
      `rb-editor` so `Esc` works cleanly across Kitty, iPad, and legacy clients
      without tearing split CSI sequences.
  - **Browser GIF/Media Viewer & Browser Git Diff Viewer (`src/webdiff.rs`, `src/liveserver.rs`, `src/editor.rs`, `src/sidebar.rs`, `src/modals/git.rs`, `src/ipc.rs`)**:
    - Expanded `LiveServer` (still zero extra crates, 2.2 MB binary) with two
      strictly HTML-escaped, CSP-hardened, read-only localhost endpoints:
      - `/__rexbench_view?path=<rel>`: dark/light responsive viewer for
        animated GIFs, PNG/JPG/WebP/AVIF/SVG/BMP/ICO, and MP4/WebM with native
        animation playback, PNG/GIF header dimensions, Fit/100%/200% zoom,
        Auto/Dark/Light/Checkerboard grid background toggle, raw file link,
        and live auto-reload on disk updates (rejects `..`, dotfiles, symlinks,
        and secret files).
      - `/__rexbench_diff` (with optional `?file=<rel>&base=<ref>`): GitHub-style
        Side-by-Side (`Split`) & `Unified` Git diff viewer with coalesced
        token-level word diff highlights (`similar`), collapsible file cards,
        file jump chips, `Wrap` and `Auto/Dark/Light` theme toggles, scroll
        preservation across auto-reloads (watches changed files + `.git/index`
        & `.git/HEAD`), inline `Preview ↗` links for changed GIFs/images, and
        strict secret/flag-injection filtering (never leaks `.env`, `.git`,
        `.pem`, `.key`, `id_rsa`, or accepts `--...` git refs).
    - Wired 1-tap `↗ Browser` / `↗ Web` pills across `rb-editor` (Row 0,
      status bar, and fallback image view when ImageMagick/sips is absent),
      inline sidebar `Git` panel (`IpcMsg::OpenBrowserDiff`), and full-screen
      `rb-git` modal (`Browser ↗`). Also fixed status-bar budget reservation so
      `live_remote_control_off` hint never crowds out right-side action pills
      (`↗ Web`, `Diff`, `Wrap`, `◫`).
  - **Pre-merge Security & Portability Audit Hardening**:
    - Jailed `/__rexbench_diff` against symlink escapes, FIFOs/devices, secret
      canonical targets, and unbounded `git diff` memory usage (`symlink_metadata`
      + `canonicalize` + `starts_with` + bounded `Stdio::piped().take(2 MB)` +
      `--no-textconv` + `O_NOFOLLOW | O_NONBLOCK` fallback + expanded secret
      blocklist covering `*.env`, `*.tfvars`, `*.secret`, `.envrc`, `.htpasswd`,
      `.pgpass`, `.my.cnf`, `.vault-token`, `.secrets`, `.credentials`).
    - Eliminated `master_fd`/`wake_fd` use-after-close FD races via shared
      `Arc<OwnedFd>` + `AtomicBool` stop + `poll()` in `EmbeddedTerm`, set
      `FD_CLOEXEC` on wake pipes and `O_CLOEXEC` on PTY slave open (guarded by
      `PTY_OPEN_LOCK`), made PTY master writes non-blocking (`O_NONBLOCK` +
      bounded poll), capped `VTerm::pending_replies` at 512 B, added bounded
      `sync_channel(64)` + 32-chunk/tick PTY drain for backpressure, clamped CSI
      numeric params + saturating arithmetic, and disabled untrusted child
      OSC 52 silent clipboard overwrites.
    - Eliminated double full-file reads in `/__rexbench_view` (reads only 24
      header bytes from the already-opened `O_NOFOLLOW` fd), added sandbox CSP
      on raw `image/svg+xml`, verified `/tmp/rexbench-u{uid}` ownership/mode,
      filtered UTF-8 C1 controls (`is_control()`) in `push_link`/`open_url`,
      capped editor untracked diff fallback at 512 KB, and fixed palette
      `term-tab toggle-split` / `term-tab split` commands.
  - Hardened IPC sockets (`src/ipc.rs`) into a `0o700` user-private directory
    with bounded per-connection reads and unique atomic temp files.
- **Interactive Demo & README Example (`examples/live-demo.html`, `docs/live-server-demo.gif`, `README.md`)**:
  - Added a self-contained HTML/CSS/JS playground (`examples/live-demo.html`)
    and a synthetically rendered, zero-metadata `GIF89a` demo
    (`docs/live-server-demo.gif`, verified to contain zero comment/XMP/EXIF
    blocks and zero personal data).
- **Verified**: `cargo test --offline` (41/41 passing, 0 warnings, including
  live PTY echo roundtrip, malformed CSI overflow + reply flood test, unified
  multi-file + terminal tabs, and `/__rexbench_view` + `/__rexbench_diff`
  security/XSS/symlink/SVG-CSP/GIF/diff tests), `cargo build --release --offline`
  (2.2 MB binary), `sh -n install.sh uninstall.sh`, full-repo privacy/metadata
  scan (zero personal paths, usernames, hostnames, IDs, or GIF metadata), and
  live headless Rex E2E + SGR mouse dogfooding in isolated temporary tabs
  (`REXBENCH_STATE=/tmp/...`) verifying: (1) 68×24 iPad width 2-pane layout,
  live PTY execution, 5 simultaneous files + `◀` tab scroll, 59ms file↔term
  switching, `Ctrl+T`/`Ctrl+W`, `⬓` bottom split + SGR divider drag, Live Server
  200 OK + shutdown on tab close, and live RSS (`rb-editor` 4.64 MB, `rb-files`
  4.21 MB); (2) inline sidebar `Find` + `Search` (glowing hardware cursor,
  `.ext` file-type filter pills, `▾`/`▸` collapse, 1-click jump) and floating
  `rb-palette`/`rb-search` SIGHUP-free open; (3) inline sidebar `Git`
  (`CHANGES`/`STAGED`, `+` staging, Commit box glowing cursor ON + bare `Esc`
  OFF, `Enter` -> formatted dual-gutter Diff in `rb-editor`, and `⤢ Full` ->
  full-screen `rb-git` -> `Enter` opening formatted untracked new-file Diff);
  and (4) 7/7 Browser GIF + Browser Git Diff checks (GIF `↗ Browser` pill ->
  `/__rexbench_view?path=demo.gif` 64×32 + raw `image/gif` + CSP; inline Git
  `↗ Web` + editor Diff `↗ Web` -> `/__rexbench_diff` Split & Unified + `<mark>`
  word diff + XSS escaping + GIF `Preview ↗` link + zero `.env` leak; live file
  edit bumping `/__rexbench_reload`; clicking `■ Stop` closing the port cleanly).
- **Untested**: physical iPad/macOS Rex client touch/trackpad gestures, live
  Safari rendering of `/__rexbench_view` and `/__rexbench_diff` via `rex open`
  over SSH, and macOS arm64 compilation (will be validated by CI on PR).

## Low-bandwidth wire encoding & low-CPU idle/active optimization (2026-12-08)

- **Why**: Keep Rexbench crisp and responsive over high-latency or lossy SSH /
  mobile connections while slashing background CPU wakeups and git subprocess
  churn when idle.
- **Wire data transfer reductions (`src/theme.rs`, `src/editor.rs`, `src/sidebar.rs`,
  `src/vterm.rs`, `src/modals/{git,history,help,palette,search}.rs`, `src/liveserver.rs`)**:
  - **Incremental SGR diffing & zero-alloc row rendering (`src/theme.rs`)**:
    `Style::write_sgr_diff` now emits only changed attribute codes (`1`/`22`,
    `3`/`23`, `4`/`24`, `9`/`29`, `58`/`59`) and changed RGB channels without
    full `\x1b[0;...m` resets or `std::fmt` overhead; `RowBuf::pad` uses
    bg-only BCE (`\x1b[K`) without resetting fg/attrs; added zero-alloc
    `push_spaces`/`push_repeat` and `finish_with_scrollbar` (`\x1b[K` + CHA
    `\x1b[colG`, replacing up to 100+ literal space bytes per row across editor,
    diff, sidebar, and embedded terminal); emitted a single `\x1b[0m` per diff
    batch instead of per row; added `ScreenDiff::compose_frame` for zero-byte
    no-op frames and cursor shape/visibility deduplication.
  - **Eliminated idle OSC 10/11 theme-polling chatter**: once CSI `?997`
    (`Event::ColorScheme`) is observed, `rb-editor` and `rb-files` stop periodic
    3-second OSC 10/11 round-trips completely (falling back to 60s only on
    terminals without `?2031`/`?997`).
  - **Cached Kitty inline image uploads (`src/editor.rs`)**: keyed by
    `(path, mtime, img_id, cols, body_h, cell_px)` so open image tabs are no
    longer re-read, re-base64-encoded, and re-transmitted on unrelated redraws.
  - **Embedded terminal & sidebar `DECSTBM` + burst coalescing (`src/vterm.rs`,
    `src/editor.rs`, `src/sidebar.rs`)**: trimmed trailing default blank cells
    in `VTerm::render_row`, added `pending_scroll_up` and scrollback `DECSTBM`
    scroll-region shifts for both top and bottom-split terminals plus all 4
    sidebar panels, skipped redraws for hidden background terminal output unless
    the tab title changes, and paced rapid PTY output bursts at ~30fps (33ms)
    while keeping keyboard/mouse input at 0ms latency.
  - **Modal `ScreenDiff` & LiveServer long-poll**: wired `ScreenDiff` +
    `compose_frame` into `rb-git`, `rb-history`, and `rb-help` (plus `DECSTBM`
    scroll in `rb-help`), and upgraded `/__rexbench_reload` to zero-CPU
    `Condvar` long-polling (`?since=<rev>`, 15s timeout, instant wake on save,
    backward-compatible immediate reply without `?since=`).
- **CPU work reductions (`src/git.rs`, `src/sidebar.rs`, `src/editor.rs`,
  `src/guard.rs`, `src/vterm.rs`, `src/modals/*.rs`)**:
  - Collapsed background sidebar git polling from 5 subprocesses every 3s down
    to 1 `git --no-optional-locks status --porcelain=v1 -b -z ...` by parsing
    the branch from `-b`, caching `rev-parse --show-prefix`/`--show-toplevel`,
    and gating `recent_commits` (`git log -n20`) on a zero-subprocess
    `git_head_fingerprint`; added exponential idle backoff (`4s -> 8s -> 16s -> 30s`)
    paired with immediate `IpcMsg::Refresh` from `rb-editor` on file save.
  - Replaced fixed 50–500ms idle poll loops with exact deadline-based `poll()`
    sleeps in `rb-editor`, `rb-files`, and all modals, pure blocking `rx.recv()`
    in healthy `rb-guard` tabs (0 idle wakeups), 1000ms idle PTY reader polls,
    O(1) cached `count_find_matches`, and stack-buffered UTF-8 rendering in
    `draw_edit_body`.
- **Verified**: `cargo test --offline` (46/46 passing, 0 warnings, including
  5 new tests covering incremental SGR/BCE scrollbar bytes, `compose_frame`
  cursor/no-op suppression, `VTerm` blank-tail trimming & scroll tracking,
  `LiveServer` long-poll instant wake, and porcelain branch + HEAD fingerprint),
  `cargo build --release --offline` (2.3 MB binary, 0 warnings),
  `sh -n install.sh uninstall.sh`, and isolated 120×40 PTY wire-byte benchmarks
  on a scratch git repo (`REXBENCH_STATE=/tmp/...`) measuring `rb-editor`
  (0 B over 4.5s idle, 387 B per DECSTBM wheel scroll, 4.61 MB RSS) and
  `rb-files` (0 B over 4.5s idle, 0 B on no-op events, 4.26 MB RSS).
- **Untested**: live Rex server E2E (Rex server not running in this sandbox),
  physical macOS/iPad Rex client rendering over real high-latency SSH/cellular
  links, and macOS arm64 compilation (will be validated by CI on PR).

## v2.3.0 Release: Collapsible Sidebar + Multi-Arch Release (2026-12-08)

- **Collapsible left sidebar (`src/ipc.rs`, `src/guard.rs`, `src/main.rs`,
  `src/sidebar.rs`, `src/editor.rs`, `src/modals/{palette,help}.rs`,
  `lua/rexbench.lua`, `README.md`)**:
  - Added per-window `sidebar_collapsed` state (`set_sidebar_collapsed` /
    `is_sidebar_collapsed`) + `IpcMsg::SetSidebarCollapsed` so `rb-guard` and
    `_heal` respect intentional sidebar collapse instead of reviving it, while
    keeping `rb-editor`'s toggle pill synced live.
  - Added a 1-click **`«`** collapse button pinned on the right edge of
    `rb-files` Row 0 (0ms exit + immediate editor expansion) and a 1-click
    **`◧`** toggle button at the left edge of `rb-editor` Row 0 (accented when
    collapsed so bringing the sidebar back on small/iPad screens is unmistakable).
  - Added `rexbench sidebar [toggle|hide|show]`, wired `Cmd+Shift+E` in
    `lua/rexbench.lua` to single-press collapse/expand, and added
    `> Sidebar: Collapse / Expand` to Quick Open.
- Bumped `Cargo.toml` / `Cargo.lock` and `install.sh` help examples to `2.3.0`
  to publish prebuilt multi-arch release tarballs (`aarch64-apple-darwin`,
  `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`,
  `aarch64-unknown-linux-gnu`) bundling PR #10 (Live Server, embedded PTY
  terminal tabs, inline sidebar Find/Search/Git, browser GIF & Git Diff viewers),
  PR #11 (low-bandwidth wire encoding & low-CPU idle/active optimizations), and
  the collapsible sidebar.
- Verified: `cargo test --offline --locked`, `cargo build --release --offline`,
  `sh -n install.sh uninstall.sh`, and GitHub Actions multi-arch CI + Release
  workflow. Untested: live Rex sidebar collapse/expand E2E (no Rex server in
  sandbox) and live install on DGX Spark / physical macOS hardware until user
  runs the installer.

## Native in-terminal Mermaid diagram rendering (2026-12-08)

- **Pure-Rust Unicode Mermaid renderer (`src/mermaid.rs`, `src/markdown.rs`,
  `src/editor.rs`, `src/main.rs`, `README.md`)**:
  - Added zero-dependency `src/mermaid.rs` rendering fenced ```` ```mermaid ````
    blocks inside Markdown Preview and standalone `.mmd`/`.mermaid` files
    (auto-opened in Preview mode with `Edit`/`Preview` toggle).
  - Supports `flowchart` / `graph` (`TD`/`TB`/`BT`/`LR`/`RL`) with multi-line
    `<br/>` / `\n` labels, line-wrapped Mermaid statements, quoted labels,
    multiple node shapes (`[rect]`, `(rounded)`, `{diamond}`, `[(cylinder)]`),
    chained edges (`A --> B --> C`), `&` groups, edge styles (`-->`, `-.->`,
    `==>`, `---`, `<-->`) and edge labels (`-->|lbl|`, `-- lbl -->`), cycle-safe
    topological layering, horizontal `LR` layout with automatic vertical
    fallback when narrower than the pane, plus `sequenceDiagram` and
    `stateDiagram`/`stateDiagram-v2`.
  - Unsupported Mermaid diagram types (`pie`, `gantt`, etc.) return `None` and
    fall back cleanly to the normal code card.
- **Verified**: `cargo test --offline --locked` (51/51 passing, 0 warnings,
  including 4 new Mermaid & Markdown integration tests),
  `cargo build --release --offline` (2.3 MB binary, 0 warnings), and
  `sh -n install.sh uninstall.sh`.
- **Untested**: live visual rendering inside physical macOS/iPad Rex clients
  and macOS arm64 compilation (validated by CI on PR).

## Nested untracked files in change lists (2026-12-11)

The Files sidebar and Git view now list individual files inside new directories.
The shared status query requests all untracked files and keeps explicitly ignored
directories collapsed. A real-repository regression test failed before the fix
and passed afterward. All 52 tests, the offline release build, and shell syntax
checks passed. Both views showed the nested files in isolated Linux Rex tabs.
Physical macOS clicks, Cmd shortcuts, macOS Rex Server, and SSH were untested.

## Read-only JSON inspection experiment (2026-12-12)

Added `--inspect-json` for scripts to list changes, compare working files
against HEAD, browse paths and read bounded text without opening Rex.
The standalone command checks existing workspace trust and reports explicit
errors. See [the v1 contract](INSPECT.md) for limits and assumptions.

All 52 unit tests and nine CLI integration tests passed on Linux, including
mixed edits, ignored replacements, path restrictions and Git side effects.
The offline release build, all four release commands in a disposable repository
and both installer syntax checks passed. Live Rex UI, macOS and SSH were
untested. No installation or deployment.

## Rolling `nightly` pre-release builds off `main` (2026-12-13)

- **Why**: Allow installing and testing commits merged to `main` across Linux
  (`x86_64` / `arm64`) and macOS (`arm64` / `x86_64`) without cutting a new
  tagged `v*` release every time, while keeping `/releases/latest` untouched
  for stable releases.
- **Changes (`build.rs`, `src/main.rs`, `src/doctor.rs`, `install.sh`, `.github/workflows/ci.yml`, `README.md`)**:
  - Added zero-dependency `build.rs` stamping `REXBENCH_VERSION` as
    `<pkg_version>-<channel>+<short_sha>` when `REXBENCH_BUILD_CHANNEL` is set
    (e.g. `2.3.0-nightly+305c94c`) while leaving tagged and local dev builds
    clean (`2.3.0`), and wired `VERSION` into `--version`, `rexbench update`,
    and `rexbench doctor`.
  - Added `--nightly` to `install.sh` (targeting the `nightly` GitHub
    pre-release, rejecting conflicting `--version` flags, printing the installed
    version string, and failing explicitly instead of silently falling back to a
    local checkout when a specific release tag is requested).
  - Extended `.github/workflows/ci.yml` so pushes to `main` (and manual
    `workflow_dispatch`) package all four target tarballs + `SHA256SUMS.txt`
    and force-update the rolling `nightly` GitHub Pre-release (`--prerelease
    --latest=false`) with commit SHA and changelog since the last `v*` tag.
- **Verified**: `cargo test --offline --locked` (52 unit + 9 CLI integration
  tests passing, 0 warnings), `cargo build --release --offline --locked`
  (2.4 MB binary, `rexbench 2.3.0`), nightly-stamped dev build
  (`rexbench 2.3.0-nightly+deadbee`), `sh -n install.sh uninstall.sh`,
  `./install.sh --help` & `--nightly --version` conflict rejection, and YAML
  validation of `.github/workflows/ci.yml`.
- **Untested locally**: GitHub Actions macOS/Linux arm64 runners, live `nightly`
  pre-release publication on `main`, and live `rexbench update --nightly`
  install on remote Linux arm64 / macOS machines (verified via PR CI + post-merge
  publish run).

## `--inspect-json` v1 compatibility policy (2026-12-14)

- **Why**: External consumers (such as an inbox dashboard) depend on the v1
  output. The spec said to ignore extra fields but never promised what Rexbench
  may change within v1, and nothing stopped a refactor from silently dropping
  a field.
- **Changes (`docs/INSPECT.md`, `tests/inspect.rs`)**: Added a Compatibility
  section: additive-only within v1 (new fields, enum values, error codes and
  operations), with removals, renames, retyping or new nullability requiring
  `schema_version` 2, and INSPECT.md as the single spec to link to. Added
  `v1_documented_fields_keep_their_types`, which checks every documented field
  and type for all four operations and the error envelope.
- **Verified**: The full `cargo test --offline` suite passed. Temporarily
  renaming `truncated` in `src/inspect.rs` made the new test fail. There were
  no runtime code changes.
- **Untested**: macOS (left to PR CI). No live Rex UI is involved.

## v2.4.0 release (2026-12-14)

- **What**: Bumped the version from 2.3.0 to 2.4.0 in `Cargo.toml`,
  `Cargo.lock` and the `install.sh` examples, so tagging `v2.4.0` publishes a
  stable release.
- **Why**: The latest stable release (v2.3.0) was missing everything merged
  since, and so was `/releases/latest`, which `install.sh` and
  `rexbench update` use by default. That includes `--inspect-json` and its v1
  compatibility policy (#15, #17), the in-terminal Mermaid renderer (#13), the
  nested untracked file listing (#14) and nightly builds (#16).
- **Verified**: `cargo test --offline`, `cargo build --release --offline
  --locked`, `sh -n install.sh uninstall.sh`, and `rexbench --version` prints
  `2.4.0`.
- **Untested**: The tag-triggered release workflow and the macOS builds (left
  to CI on the tag).

## General top/bottom split, intra-pane tab drag & cross-pane Pick & Drop merge (2026-12-21)

- **What**:
  - Generalized `rb-editor`'s bottom split (`⬓`) to host **both files and live
    embedded terminals** using stable `Doc` IDs and disjoint top (`tab_order`)
    / bottom (`bot_tabs`) tab groups. Collapsing the bottom split (`⬓` or `×`)
    merges docked tabs back into Row 0 (zero hidden files or background
    terminals) while keeping soft `last_docked` memory so tapping `⬓` again
    snaps still-open tabs right back into the bottom split.
  - Added **intra-pane tab drag** (horizontal live reorder along Row 0 or the
    bottom divider bar, drag downward to dock in the bottom split, drag upward
    to promote to top tabs, or drag to left/right edges to pop out into a new
    Rex split pane for both files and live terminals).
  - Added **2-tap cross-pane Pick & Drop** (`⇄` pill in Row 0 — including empty
    `Welcome` panes — and on the bottom split divider bar next to `▲ ▼ ×`, or
    right-clicking any tab) to move a single tab, a whole bottom split group,
    or every tab in a pane into a sibling `rb-editor`'s Top Tabs / Bottom Split,
    pop out into a new Rex split, or tile/swap/close empty panes via a 5-zone
    spatial overlay (`above` / `below` / `left` / `right` / `swap` via
    `rex move` / `rex swap` in `src/rex.rs`).
  - Added cross-platform Unix socket **`SCM_RIGHTS` FD passing** (`src/ipc.rs`)
    and `VTermSnapshot` serialization (`src/vterm.rs`) for zero-downtime live
    PTY migration across `rb-editor` panes, plus **Smart Survivor** (keeping
    the terminal-owning pane alive on full-pane merge so `$REX_BLOCK` stays
    live) and `REX_SESSION`/`REXBENCH_WINDOW` fallback in `rex::whoami()` for
    `rexbench` commands inside migrated shells.
- **Why**: Allow seamlessly merging a side-by-side split pane (or moving an
  individual file/terminal tab) into another editor pane's top tabs or bottom
  split without fighting Rex's per-pane mouse boundary or killing live shells.
- **Verified**:
  - `cargo test --offline` (60 unit tests + 10 CLI integration tests passing,
    0 warnings, including `VTermSnapshot` roundtrip, live PTY transfer keeping
    shell env alive, `SCM_RIGHTS` Unix-socket FD passing, general top/bottom
    file+terminal split with soft `⬓` memory, intra-pane drag reorder/dock/
    promote, and cross-pane transfer + Smart Survivor merge).
  - `cargo build --release --offline` (2.6 MB release binary, 0 warnings) and
    `sh -n install.sh uninstall.sh`.
  - Live headless Linux Rex E2E in an isolated temporary tab
    (`REXBENCH_STATE=/tmp/...`) using synthetic SGR mouse clicks verifying
    2-pane `⇄` → drop overlay → Smart Survivor merge to bottom split (keeping
    live bash env + valid `$REX_BLOCK`), collapse-merge to Row 0 + soft `⬓`
    re-dock, real cross-process `SCM_RIGHTS` live PTY pop-out to a new Rex
    pane, and 5.1 MB live RSS.
- **Untested**: Real macOS/iPadOS Rex client touch/trackpad drags, macOS arm64
  `SCM_RIGHTS` compilation/runtime (to be validated by GitHub Actions CI on PR),
  and SSH hosts.

## In-place CLI launch, side-by-side wrap & floating Agent Drawer pill (2026-12-21)

- **What**:
  - **In-place CLI mode (`rexbench`, `rexbench .`, `rexbench here`)**: runs
    `rb-editor` directly in the foreground of an interactive Rex shell pane
    (spawning `rb-files` on the left, zero extra Rex tab, zero extra stacked
    `rb-term`), inheriting `.venv`/env purely in OS memory without passing
    secrets over Rex `--env` metadata. Exits cleanly back to the waiting shell
    prompt on `Ctrl+Q` or `Cmd+Shift+B` (`rexbench toggle`/`unwrap`), restoring
    the block's original label; non-TTY invocations automatically fall back to
    non-destructive wrap.
  - **Side-by-side non-destructive wrap (`Cmd+Shift+B` / `rexbench wrap`)**:
    wraps live terminals and coding agents side-by-side (`rb-files` 22% |
    `rb-editor` 45% | `rb-term` 33%) without touching or restarting the running
    process, anchoring `rb-editor` beside `rb-term` even when `rb-files` was
    already open.
  - **Floating/Minimizable Agent Drawer (`Cmd+Shift+J` / `rexbench agent`) &
    live status pill in `rb-editor`**: added `session.float_block`,
    `session.move_block`, and live foreground-process + OSC 7501
    `program_status` polling (`src/rex.rs`, `src/guard.rs`). `rb-editor` Row 0
    renders a clickable pill (`●`/`▸`/`◈`/`◐`/`!`/`✓`/`✗` + program name + `▾`)
    that floats/minimizes the wrapped agent to 0 px in one click or keypress
    while keeping it visibly tracked, plus an inline `Float` / `Minimize` /
    `Dock Right` / `Dock Below` action bar on `▾` or right-click.
  - **Subtle bug fixes**:
    - Removed default `Ctrl+W` (`block.close`) and `Ctrl+T` bindings on
      wrapped `rb-term` panes in `lua/rexbench.lua` so live coding agents and
      shells keep native `Ctrl+W` (delete word) and `Ctrl+T` (todos/fzf).
    - Persisted and restored original Rex pane labels across wrap/in-place
      and unwrap instead of hardcoding `"shell"`.
    - Fixed `cmd_unwrap` to re-dock floating/minimized `rb-term` blocks back
      into the tiled layout before closing `rb-files`/`rb-editor` so unwrapping
      never strands an empty tiled tab.
    - Guarded `cmd_reload` and cross-pane merges against calling `close_block`
      on an in-place `rb-editor` (which would kill the user's shell).
    - Fixed early-exit paths in `run_editor_with_opts` so dirty tabs always
      autosave before exit.
    - Persisted custom sidebar width (`sb_ratio`) per tab with a global
      fallback (`default`) across `Cmd+Shift+E`, clicking `«`, and `_guard`
      divider drags, plus a detached post-mount `session.resize_pane`
      reinforcement (`_apply_sb_ratio`) and 700 ms guard grace window so
      clients that snap newly mounted splits to `0.50` always settle back to
      your saved sidebar width.
- **Why**: Give users a zero-clutter in-place CLI launch for quick shell
  sessions and a non-destructive, zero-restart side-by-side + floating/minimized
  drawer workflow for live coding agents without losing screen space or
  forgetting background agents.
- **Verified**:
  - `cargo test --offline --locked`: 65 unit tests + 10 CLI integration tests
    passing, 0 warnings (including `orig_label` + `inplace` + `sb_ratio` state
    roundtrips, `ExternalTermInfo` IPC, `extract_process_label`,
    `extract_program_status` priority, `sidebar_ratio` / `sidebar_after_block`,
    and `rb-editor` live agent pill + action bar + in-place `Ctrl+Q`).
  - `cargo build --release --offline --locked`: 2.7 MB release binary, 0
    warnings; `sh -n install.sh uninstall.sh` clean.
  - Live headless Linux Rex E2E in an isolated temporary tab
    (`REXBENCH_STATE=/tmp/...`): verified side-by-side `rexbench wrap`, live
    `● bash ▾` → `▸ bash ▾` (minimized) → `◈ bash ▾` (floating) pill sync,
    `dock-below` / `dock-right`, `rexbench unwrap` from minimized state
    re-docking and restoring custom label `"my-agent"` with live shell env
    intact, `rexbench .` in-place launch, `rexbench sidebar` collapse/expand
    restoring custom width (`0.170`), simulated `0.50`-snap recovery (`0.210`),
    and `rexbench toggle` exiting cleanly back to `"custom-shell"` with env
    preserved.
  - Manually verified sidebar drag + `Cmd+Shift+E` persistence on macOS Rex
    client.
- **Untested**: Real macOS/iPadOS Rex client `Cmd+Shift+J` / `Cmd+Shift+B`
  interactions across all viewport sizes, macOS arm64 native runtime (build
  validated by CI on PR), and SSH hosts.

## v2.5.0 release (2026-12-21)

- **What**: Bumped the version from 2.4.0 to 2.5.0 in `Cargo.toml`,
  `Cargo.lock`, and the `install.sh` examples so tagging `v2.5.0` publishes a
  stable multi-arch GitHub Release.
- **Why**: Ship the unified pane/tab management and agent workflow milestones
  in `/releases/latest` (used by `install.sh` and `rexbench update`),
  including general file+terminal bottom splits with soft `⬓` memory,
  intra-pane tab drag, 2-tap cross-pane Pick & Drop merge with live `SCM_RIGHTS`
  PTY migration and empty-pane tiling (#19), plus in-place CLI launch
  (`rexbench` / `rexbench .`), side-by-side non-destructive wrap (`Cmd+Shift+B`),
  floating/minimizable Agent Drawer (`Cmd+Shift+J`) with live OSC 7501 status
  pill, sidebar width persistence across toggles, and `rb-term` `Ctrl+W`/`Ctrl+T`
  fixes (#20).
- **Verified**: `cargo test --offline --locked`, `cargo build --release
  --offline --locked`, `sh -n install.sh uninstall.sh`, and
  `target/release/rexbench --version` prints `rexbench 2.5.0`.
- **Untested**: Tag-triggered Release workflow artifacts and macOS builds
  (validated by GitHub Actions CI on PR and tag).

## VS Code-grade editor navigation, smart comments, auto-close, Shift+Click & `⚙ Settings` tab (2026-12-21)

- **What**:
  - **Isolated Rex / macOS keymap shims (`src/keymap.rs`, `src/theme.rs`, `src/editor.rs`, `src/ipc.rs`)**:
    - Consolidated all macOS / Rex terminal input shims into a single dedicated
      module `src/keymap.rs` (toggleable via `macos_readline_keys` in Settings):
      Rex's `Option+←/→` (`Alt+b`/`Alt+f`), `Cmd+←/→` (`Ctrl+A`/`Ctrl+E`),
      `Cmd+Backspace` (`Ctrl+U`) + `Ctrl+K`, `Alt+d`, **`Option+A` (`Alt+A`) /
      `Cmd+A` Select All**, and `Option+Click` (`SGR btn=8`) / `Shift+Click`
      selection extension vs `Cmd+Click` / `Ctrl+Click` Go-to-Definition.
    - Added a dedicated **`⌨ Keyboard & Rex Notes`** subtab inside `⚙ Settings`
      (alongside `⚙ Preferences` and `Open settings.json ↗`) documenting all
      editor/workbench shortcuts and every Rex terminal translation quirk in
      plain English.
  - **Word & line navigation/editing (`src/theme.rs`, `src/editor.rs`)**:
    - Handled Rex Mac App's Kitty-encoded `Option+←/→` (`\x1b[98;3u` `Alt+b` /
      `\x1b[102;3u` `Alt+f`, plus `Shift` variants) alongside standard
      `Alt/Ctrl+←/→` in both `rb-editor` and `LineInput` (Find/Replace bar,
      Quick Open, Project Search, Git commit).
    - Replaced naive word skipping with shared VS Code-style 3-class word
      boundaries (`word_left_col` / `word_right_col` stopping cleanly on word
      tokens and punctuation runs, plus optional `camelCase`/`snake_case`
      subword mode).
    - Added `Option/Ctrl+Backspace` and `Option/Ctrl+Delete` (`Alt+d`) word
      deletion, `Cmd+Backspace`/`Delete` line-part deletion, `Cmd+←/→` (smart
      Home/End), `Cmd+↑/↓` (top/bottom of file), `Option+↑/↓` (move lines),
      `Option+Shift+↑/↓` (duplicate lines), `Cmd+Enter` / `Cmd+Shift+Enter`
      (insert line below/above), `Cmd+Shift+K` (delete lines), plain `←/→`
      selection collapse, top/bottom drag-edge auto-scroll, and **`Option+Click`
      / `Shift+Click`** range selection across top and bottom editor splits
      (since Rex Mac App reserves `Shift+Click` locally for native terminal
      mouse-reporting bypass while forwarding `Option+Click` as SGR `btn=8`,
      `Option+Click` extends selection anywhere in the editor/Find bar while
      `Cmd+Click` via Kitty `>31u`, `Ctrl+Click`, `F12`, and Right-Click handle
      Go-to-Definition; `Shift+Click` also works in terminals that forward it).
  - **Smart `Cmd+/` comments (`src/syntax.rs`, `src/editor.rs`)**:
    - Commenting a blank or whitespace-only line now inserts the comment prefix
      at the existing indent and places the cursor right after it (and toggles
      cleanly back off); preserves cursor & selection offsets, excludes trailing
      col-0 lines on multi-line selections, skips blank spacer lines inside
      mixed blocks, supports VS Code-aligned multi-line comments, and wraps
      HTML/CSS block delimiters (`<!-- … -->`, `/* … */`).
  - **Auto-close pairs & comment continuation (`src/editor.rs`)**:
    - Auto-closes `()`, `[]`, `{}`, `""`, `''`, `` `` `` (with selection
      wrapping, closer skip-over, empty-pair Backspace removal, and apostrophe /
      Rust lifetime `&'` guards) and continues `//`/`///`/`//!`/`#`/`--`
      comments on Enter (exiting cleanly when pressing Enter on an empty comment
      line).
  - **Markdown Preview clickable links, centered layout & Scroll Beyond Last Line (`src/ipc.rs`, `src/editor.rs`)**:
    - Registered clickable link hitboxes (`TabHit::MarkdownLink`) on rendered
      Markdown links (with status-bar hover preview `↗ <target>`): relative file
      links (`./note.md`, `../foo.rs:42`, extensionless `.md`, `#anchor`) open
      directly in Rexbench tabs (pushing to `◀ Back`), same-file `#anchors`
      scroll to matching headings, and `http(s)://` URLs open via `rex open`.
      Single-clicking plain Preview text focuses without switching to Edit
      (double-click or `Edit` pill / `e` enters Edit). Centered wide-screen
      Markdown Preview cleanly (removed `.min(4)` clamp) with 1 row of top
      breathing room and a right-edge scrollbar.
    - Added `scroll_beyond_last_line` (default ON, toggleable in `⚙ Settings`)
      across Edit, Diff, and Markdown Preview with subtle dimmed `~` gutter
      markers past EOF (Edit/Diff) and a `──── end of document ────` divider
      in Markdown Preview.
  - **Interactive `⚙ Settings` editor tab (`src/ipc.rs`, `src/editor.rs`,
    `src/sidebar.rs`, `src/modals/{palette,help}.rs`, `src/main.rs`)**:
    - Added `DocMode::Settings` (`⚙ Settings` tab in Row 0) with live-persisted
      toggles (`autosave`, `soft_wrap`, `scroll_beyond_last_line`,
      `auto_close_pairs`, `continue_comments`, `align_multiline_comments`,
      `subword_navigation`, `follow_file`, `show_ignored`, and current
      Workspace Trust), 1-click `Open settings.json ↗`, shortcut quick-reference,
      and `IpcMsg::SettingsChanged` live sync across sibling editor/sidebar
      panes. Accessible via `⚙` in the editor tab bar, sidebar footer, Welcome
      screen, `> Settings` in Quick Open, and `rexbench settings`.
- **Why**: Fix macOS `Option+←/→` word navigation (which Rex Mac App sends as
  `Alt+b`/`Alt+f` in Kitty format), blank-line `Cmd+/`, Shift+Click block
  selection, Markdown relative links, and scroll-beyond-EOF ergonomics, and give
  users a discoverable in-editor Settings tab to customize editing behavior
  without hand-editing JSON.
- **Verified**:
  - `cargo test --offline`: 72 unit tests + 10 CLI integration tests passing, 0
    warnings (including `test_rex_compat_keymap_mappings`,
    `test_kitty_full_flags_modifiers_releases_and_shifted_text`,
    `test_word_boundaries_subword_and_rex_alt_bf_in_line_input`,
    `test_word_nav_line_ops_shift_click_and_rex_alt_bf`,
    `test_smart_comments_auto_close_and_comment_continuation`,
    `test_settings_tab_toggle_persist_and_open_json`,
    `test_markdown_clickable_relative_links_and_scroll_beyond_eof`, and expanded
    `test_settings_defaults`).
  - `cargo build --release --offline`: 2.7 MB release binary, 0 warnings;
    `sh -n install.sh uninstall.sh` clean.
  - Live headless Linux Rex E2E in an isolated temporary tab
    (`REXBENCH_STATE=/tmp/...`): verified `⚙` tab-bar pill, `rexbench settings`
    opening the Settings tab and persisting `Space` toggles to isolated
    `settings.json`, Kitty `\x1b[102;3u` (`Alt+f`) + `\x1b[127;3u`
    (`Option+Backspace`), blank-line `Cmd+/` + typing, comment continuation on
    Enter + empty-comment exit, auto-close pairs, and 5.0 MB live RSS.
- **Untested**: Physical macOS client Option/Shift+Click/Cmd keypresses and
  macOS arm64 runtime (build to be validated by GitHub Actions CI on PR).

## Markdown LaTeX Math Preview & 1-Click Browser KaTeX Viewer (2026-12-21)

- **What**:
  - **Pure-Rust Unicode LaTeX math engine (`src/math.rs`, `src/markdown.rs`)**:
    - Enabled `pulldown-cmark` `Options::ENABLE_MATH` so `$...$` inline math and
      `$$...$$` display math are parsed natively without underscores (`d_P(m)`,
      `B^{0''}_{\rm pf}`) getting corrupted into Markdown emphasis.
    - Built zero-dependency `src/math.rs` supporting Greek letters, logic &
      quantifiers, set theory, relations, calculus/operators, blackboard bold /
      script / fraktur / TeX font switches (`{\rm pf}`), fractions, roots,
      combining accents, clean whole-token Unicode superscripts/subscripts with
      readable `_pf`/`_(...)` fallback, multi-line environments
      (`aligned`/`cases`/`gather`), top-level `\boxed{...}` Unicode boxes, and
      right-aligned `\tag{...}` equation numbers.
    - Shared `slugify_heading` in `src/markdown.rs` across terminal and browser
      previews.
  - **1-click `↗ Browser` Markdown + KaTeX live preview (`src/liveserver.rs`,
    `src/webdiff.rs`, `src/editor.rs`)**:
    - Added `/__rexbench_md?path=...` to the hardened loopback `LiveServer`
      (`O_NOFOLLOW | O_NONBLOCK`, workspace root jail, dotfile/secret blocking,
      strict HTML escaping of raw HTML, CSP allowlisting only
      `https://cdn.jsdelivr.net` for KaTeX JS/CSS/fonts, `trust: false`).
    - Progressively enhances `.rb-math` / `.rb-math-display` elements with
      KaTeX `0.16.11` while pre-rendering Rust Unicode math inside every node as
      an instant offline fallback.
    - Rewrites relative `.md` links to `/__rexbench_md?path=...#anchor` with
      matching heading `id="..."` slugs, rewrites relative images/media, blocks
      `javascript:`/`data:` URLs, preserves scroll across auto-reloads on save,
      and surfaces the `↗ Browser` / `↗ Web` pill on Markdown tabs and preview
      status bars.
- **Why**: Make math-heavy Markdown papers readable both directly inside the
  terminal preview pane (zero bloat, zero external dependencies) and in full
  publication-grade TeX typography one click away in the browser (including over
  SSH via `rex open`).
- **Verified**:
  - `cargo test --offline`: 76 unit tests + 10 CLI integration tests passing, 0
    warnings (including `test_inline_and_display_busy_beaver_equations`,
    `test_fractions_roots_fonts_and_environments`,
    `test_markdown_renders_inline_and_display_latex_math`, and
    `test_markdown_browser_endpoint_katex_links_and_security`).
  - `cargo build --release --offline`: 2.8 MB release binary, 0 warnings;
    `sh -n install.sh uninstall.sh` clean.
  - Live headless Linux Rex E2E in an isolated temporary tab
    (`REXBENCH_STATE=/tmp/...`): verified inline `$x=\Omega$` / `$B^x(l)$`,
    boxed display equation `\boxed{B^{0''}_{\rm pf}(t)<L(t+a).} \tag{1}` with
    Unicode box and right-aligned `(1)`, `↗ Web` / `↗ Browser` pill, EOF marker,
    and 5.0 MB (`5072 KB`) live `rb-editor` RSS.
- **Untested**: Live KaTeX rendering in a real browser against jsDelivr CDN
  (offline fallback and generated HTML/CSP were unit-tested) and macOS arm64
  client/server runtime (CI will validate macOS build on PR).

## Cross-Pane Tab Reuse, Unified Split Menu & Sync-on-Save Duplicates (2026-12-21)

- **What**:
  - **Zero-subprocess cross-pane tab manifest & reuse (`src/ipc.rs`, `src/guard.rs`,
    `src/editor.rs`, `src/sidebar.rs`, `src/modals/mod.rs`, `src/main.rs`)**:
    - Each `rb-editor` pane publishes its open file tabs (canonical path,
      active flag, `DocMode`) to `state_dir()/open_tabs/<block_id>` (cleaned up
      on exit) while `guard.rs` keeps `state_dir()/editors/<window_id>` and
      `IpcMsg::SyncEditors` in sync via Rex's event stream (zero polling, zero
      `session.view` subprocesses on open/jump/save).
    - Added `Settings::reuse_open_tab` (default ON, toggleable in `⚙ Settings`)
      so Go-to-Definition, Markdown links, Sidebar clicks, Quick Open, Project
      Search, and `rexbench open` focus an existing pane in the same tab that
      already holds the file (ranking mode match > visible/active tab > focused
      pane) instead of creating unintended duplicates.
    - Extended `IpcMsg::Open` with optional Markdown `#anchor` (now scrolling
      both Preview and Edit modes) and cross-pane `BackSpotPayload` so `◀ Back`
      / `Ctrl+B` jumps focus right back to the origin pane (falling back locally
      if the origin pane was closed). Fixed `cmd_editor_ipc` so `def`/`back`/
      `popout`/`split --copy` do not steal focus back after cross-pane jumps.
  - **Open links & definitions to the side (`src/editor.rs`, `src/keymap.rs`,
    `src/modals/help.rs`)**:
    - `Cmd+Click`, `Option+Click`, `Middle-click`, or `Right-click` on a
      Markdown link (including same-document `#anchor` links) opens the target
      in an adjacent sibling pane (preferring a sibling that already holds it,
      otherwise any existing sibling pane, or spawning a right split if only one
      editor pane exists) without moving the current pane.
    - `Option+F12`, `Option+Cmd+Click`, and `Option+Ctrl+Click` invoke
      Go-to-Definition to the side. Documented all gestures and `◫ ▾` split menu
      shortcuts in `⚙ Settings → ⌨ Keyboard & Rex Notes` and the Help modal.
  - **Always-visible unified `◫ ▾` split menu pill & Duplicate View
    (`src/editor.rs`, `src/modals/palette.rs`, `src/main.rs`)**:
    - Replaced the conditional `◫` button with an always-visible `◫ ▾` pill on
      file status bars opening a lightweight Row-0 inline menu bar:
      `⧉ Duplicate →`, `⧉ Duplicate ↓` (works even with 1 tab open),
      `◫ Move →` (when >1 tab), and `+ New Split`.
    - Also wired Duplicate View into right-click tab Move Mode (`⧉ Duplicate →`),
      Quick Open `>` commands, and `rexbench split --copy` / `--copy-below`.
  - **Bandwidth-friendly sync-on-save (`src/editor.rs`)**:
    - Saves (manual `Cmd+S`, 1 s autosave, pane-close autosave, and `Focus(false)`
      flush when Autosave is ON and a sibling holds the same file) broadcast
      `IpcMsg::Reload` only to sibling panes holding that file.
    - Added `Doc::reload_preserving_cache` to update the `Rope` in place while
      preserving cached `head_text`, `diagnostics`, scroll/cursor, and `DocMode`
      and recomputing `gutter_marks` synchronously — avoiding double-redraw
      flicker so `ScreenDiff` transmits only changed screen rows (0 body bytes
      for off-viewport edits or background tabs) and flagging `disk_conflict`
      rather than clobbering unsaved edits in a sibling pane.
- **Why**: Avoid scattering duplicate tabs across split panes when following
  definitions/links or opening files, while making intentional side-by-side
  views of the same file one click away and snappy over slow SSH links.
- **Verified**:
  - `cargo test --offline`: 80 unit tests + 10 CLI integration tests passing, 0
    warnings (including `test_open_tabs_manifest_and_pane_ranking`,
    `test_unified_split_menu_pill_and_actions`,
    `test_reload_preserving_cache_minimal_diff_and_conflict_guard`, and
    `test_markdown_anchor_in_edit_mode_and_cross_pane_back_fallback`).
  - `cargo build --release --offline`: 2.9 MB release binary, 0 warnings;
    `sh -n install.sh uninstall.sh` clean.
  - Live headless Linux Rex E2E in an isolated temporary tab
    (`REXBENCH_STATE=/tmp/...`): verified always-visible `◫ ▾` at 1 tab,
    `rexbench split --copy`, `open_tabs` manifests, `rexbench open` pane reuse,
    cross-pane Go-to-Definition + `◀ Back` focus return, synthetic SGR click on
    Markdown link jumping across panes + scrolling to `#anchor`, FocusOut
    flush sync-on-save across duplicate views, and 5.3–5.4 MB live `rb-editor`
    RSS.
- **Untested**: Physical macOS client clicks/Cmd keypresses, macOS arm64
  runtime, and real high-latency SSH links.

## External Links: Native OSC 8 Hyperlinks & Remote-Control-Free Fallback (2026-12-21)

- **What**:
  - **Native OSC 8 on external Markdown links (`src/editor.rs`, `src/theme.rs`,
    `src/rex.rs`)**:
    - Wrapped external `http://`, `https://`, and `mailto:` links in
      `draw_markdown_body_at` with `RowBuf::push_link` (OSC 8 hyperlinks), so
      `Cmd+Click` directly on any external link in Markdown Preview opens it
      natively via Rex without needing Remote Control enabled.
    - Enabled `mailto:` in `RowBuf::push_link` and `rex::open_url`.
  - **Honest error reporting + clickable status-bar fallback (`src/editor.rs`)**:
    - Routed external `open_url` calls (Markdown links & embedded terminal
      OSC 8 clicks) through `live_open_tx`/`live_open_rx` instead of silently
      discarding errors.
    - When `rex open` fails (e.g., Remote Control is off), Rexbench
      automatically copies the URL to clipboard (OSC 52) and renders a steady
      clickable OSC 8 link banner on the status bar (`↗ <url> · Cmd+Click to
      open (copied) ×`, dismissible via `×` or `Esc`).
- **Why**: Previously, clicking external URLs in Markdown Preview displayed
  `"Opening <url>"` and silently failed whenever Rex Remote Control was off.
- **Verified**:
  - `cargo test --offline`: 81 unit tests + 10 CLI integration tests passing, 0
    warnings (including `test_external_markdown_link_osc8_and_fallback_banner`).
  - `cargo build --release --offline`: 2.9 MB release binary, 0 warnings;
    `sh -n install.sh uninstall.sh` clean.
- **Untested**: Physical macOS Rex client `Cmd+Click` on rendered OSC 8 links.
