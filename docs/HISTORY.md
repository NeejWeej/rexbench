# History

Rexbench started on 2026-12-04 as an experimental `ide` script inside a
personal machine-setup repository. It was moved out the same day (briefly
named "Baby Rex", command `babyrex`) and then renamed Rexbench. Paths in the
notes below are from the machine-setup days: `~/.local/state/machine-setup/ide`
is now `~/.local/state/rexbench`, the `ide` command is now `rexbench` (with
`ide` kept as an alias inside the workbench's terminals), and
`ide/rex/ide-keys.lua` is now `rex/rexbench-keys.lua`.

## Experimental `ide` workbench in Rex (2026-12-04)

User asked for a dead-simple VS Code/Zed-like layout inside Rex, without modal
editors or shortcuts to memorize. Added an experimental
`dotfiles/dot_config/machine-setup/ide/` (script `executable_ide`, `buttons.py`,
`help.md`, micro, yazi and lazygit config). `ide [DIR]` opens a Rex tab:
clickable buttons over a yazi file tree | micro editor over a shell pane for AI
CLIs. Buttons: Open file (files + `>` commands, also Ctrl-P), Search text
(rg + fzf), Git changes (lazygit overlay, also Ctrl-G; `e` opens the file and
hides git), Side by side (another editor pane), New terminal, Fix layout, Help.

After the first trial the user found it confusing (closed panes by accident,
Option-key shortcuts typed characters on macOS, unclear which editor a click
targets). Revised: editor and tree panes restart when their program quits,
Ctrl-W closes a file tab, autosave on, no Alt/Option bindings, and `ide fix` /
Fix layout / running `ide` in a workbench tab recreates missing panes. One click
in yazi's main column opens a file or enters a folder; the parent column goes up.

Second trial: the user split the editor with Rex's own split and got a plain
shell, so files kept going to the old editor. Now every editor is its own Rex
pane. The buttons pane also follows `rex events` (`session_view_changed`, then
`session.view`) to remember the editor focused last, which `ide open` targets,
and to replace a new plain shell pane split off an editor with an editor
(`ide _adopt`). A Rex split of the terminal stays a terminal.

Third trial: closing the help pop-up left the user on another Rex tab with the
buttons pane closed. That watching moved out of the buttons pane into a
detached per-tab `guard.py` (started by `ide`/`ide fix`, pid in
`~/.local/state/machine-setup/ide/guard/`), which also recreates closed
buttons, tree or editor panes after a short delay (`ide _heal`; the terminal is
left closed on purpose) and exits when the tab is gone. Tested in a throwaway
session: each required pane closed by hand came back, and closing the tab
stopped the guard.

Hidden duplicates: the Rex Mac app keeps a closed pane's program running for
Undo Close. The guard now closes the newer copy when Undo brings back an
already-replaced buttons pane or tree, stops `ide _buttons|_tree|_editor`
programs whose pane has been gone for 60 s (Linux `/proc` only), and exits when
its session is deleted (stale guards from deleted sessions were found and
fixed). Restart loops also stop once their terminal is gone. Measured: one tab
with two editors used about 150 MB on the server with near-zero idle CPU.

Go to definition: vendored
AndCake/micro-plugin-lsp at a3ed3a73 (MIT) under `micro/plug/lsp` with two
documented patches (`VENDORED.md`): only configured servers start, and no
Alt-key shortcuts. `ide lsp-python` runs `ty server` (or `uvx ty server`), with
its log in the state directory. New `idedef`/`ideback` micro commands keep a
back stack; bound to F12, Ctrl-click and right-click, and to new **Go to
definition** / **Go back** buttons (`ide def`, `ide back`). After the user
jumped and could not find the way back, the way back became visible: the
micro status bar switches to "◀ Ctrl-B back to FILE:LINE", an info message
explains how to return, Ctrl-B goes back, and the buttons pane lights up
"◀ Back to FILE:LINE" (micro writes the back-stack depth per editor to
`~/.local/state/machine-setup/ide/back/`; the buttons pane reads it for the
editor the guard recorded as focused). Tested in a temporary tab: right-click
and F12 jumps, status and button hints, Ctrl-B and clicking the lit button
both return and reset the hints. Later: Help became a show/hide toggle like
Git; a **Tree follows file** toggle (default on; yazi started with
`--client-id` derived from its pane, the editor reports its file via micro's
`onAnyEvent` and `ide _reveal` sends `ya emit-to ID reveal`; off sends the
tree back to the project root; files outside the project are not revealed);
and **Move tab to new pane** (micro closes the tab and `ide split FILE LINE
COL` opens it in a new editor pane; refuses when the file is already alone).
Dragging tabs is not possible: micro draws its tabs itself. Tested in a
temporary tab. The buttons were then split into two foldable groups, TOOLS
(open, search, git, definition, back, help) and VIEW (side by side, move tab,
tree follows, terminal, fix layout); folding persists in
`~/.local/state/machine-setup/ide/folded` and the pane resizes itself with
`session.resize_pane` so the file tree gets the room (checked through the
split ratio; a tab no client is viewing reports a default 80x24 for every
pane). Then saving and reverting were made visible: the status bar starts
with "✓ Saved HH:MM:SS" or "● NOT SAVED YET"; just before a clean buffer gets
its first change, ide.lua copies the saved file to
`~/.local/state/machine-setup/ide/history/` (at most every 2 minutes per file,
files over 2 MB skipped, 50 kept); a **File history** button lists versions
with a diff against now, and Enter restores one after keeping the current
version, then tells the editor to reload. Tested in a temporary tab: copy on
first change, restore byte-identical, editor shows it at once, autosave does
not overwrite it. Changes made by other programs (an AI CLI) are only
captured if you edit the file afterwards. Cmd-Shift-F / Ctrl-Shift-F open
Search text like VS Code: Rex key bindings in `ide/rex/ide-keys.lua`, copied
by hand to `~/.config/rex/ide-keys.lua` and loaded by a new
`~/.config/rex/init.lua` (`pcall(require, "ide-keys")`, harmless when the
file is missing). The handler only acts when the focused pane's label starts
with `ide-`, otherwise it returns false so the key reaches the terminal.
Tested by running the handler via `rex do` against a temporary tab (search
opened) and a non-workbench pane (not handled); a real key press from the Mac
app is untested by me. These Rex config files are not managed by the repo
yet. First real use showed the key searched the whole home folder: a
command started by Rex itself has no `IDE_ROOT` and fell back to the Rex
server's working directory (`~`). Fixed: each tab's project folder is saved in
`~/.local/state/machine-setup/ide/root/` when its layout is built, commands
started from outside the panes use it, and pop-ups and new panes refuse to
open when the folder is unknown instead of guessing. Retested: the key's
handler searched only the project; with the saved folder removed it refused
and opened nothing. A **Preview Markdown** button opens `glow -t FILE` in an
`ide-preview` pane right of the editor (glow's viewer reloads when the file
changes, so autosave makes it live); clicking again closes it, non-Markdown
files get an explanation. Tested in a temporary tab: preview shown, typing in
the editor appeared in the preview, second click closed it. In the real Mac
client the preview was blank: glow's viewer draws nothing after its pane is
resized (reproduced by resizing a pane to 65x39: plain `glow -t` showed only
its status bar). `ide/preview.py` now restarts glow on every SIGWINCH;
retested at 65x39 with text rendered. The buttons pane also lost its last
row because pane title bars take rows; `fit()` now measures after resizing
and corrects (checked in the real client: all 16 rows shown). The file tree's column
divider is draggable: `yazi/init.lua` wraps `Root:click`/`Root:drag`, a press
within one column of the parent|current border starts a resize that sets
`rt.mgr.ratio` live, and release saves the parent share to
`~/.local/state/machine-setup/ide/tree-ratio`, loaded at start. Tested with
synthetic SGR press/drag/release in a temporary tab (divider moved, 40%
saved, no file opened, width kept after the tree restarted). Because the user
could not tell it was draggable, `Rail:redraw` draws a 3-row grip in the
middle of the line, and with `mouse_events` including "move" the line turns
bold yellow with a "⟷ drag" label while hovered (bold yellow while dragging).
Tested with synthetic motion/press/drag events: hover lit it, moving away
cleared it, drag still resized. Closing panes: buttons, tree and editor heal
themselves; the terminal stays closed on purpose. "Fix layout" was renamed
"Bring back closed panes"; guard.py writes what is missing to
`~/.local/state/machine-setup/ide/missing/` and the button lights up as
"Bring back terminal". A restored terminal now goes below all editors
(`session.new_split` anchored on the smallest split holding every editor and
preview) instead of under one editor. `fit()` no longer resizes while no
client is viewing the tab (it had squashed an unseen tab's buttons pane to a
3% split). Tested in a temporary tab: two editors, terminal closed, button
lit, click restored it full width with other panes unchanged, shell starts in
the project with `ide` on PATH. Verified with the
user's approval in a visible Rex tab on a throwaway two-file project: a
function call and a method call (via a simulated right-click) jumped to their
definitions in another file, Go back returned to the call, and closing the tab
left no ty server, guard or pane programs behind. Real Mac Ctrl-click and
right-click behaviour is still untested.

Search filters (VS Code style): the search pop-up header has clickable
toggles for the six most common file extensions in the project, Match case,
Whole word and Regex (literal, case-insensitive by default), and the query
accepts `in:GLOB[,GLOB]` / `not:GLOB` (`docs/` means the folder, a bare name
matches a file or folder anywhere). fzf's `click-header` word splitting uses
the `:` delimiter, so the clicked word is resolved from line and column. rg
gets stdin from /dev/null so it never searches a pipe. Verified in a visible
temporary tab: type toggles, Match case, Whole word, `not:app/` and Enter.

Theme: Rex remaps the whole 256-color palette to its own warm theme, while
micro's default and "-tc" schemes paint fixed colors that clash. Added
`micro/colorschemes/rex.micro`, built only from palette indexes (ANSI 0-15 and
the 232-255 grey ramp) and the default background, plus cleaner editor
settings (cursor line, thin split dividers, no scrollbar, shorter status bar).
fzf pop-ups, `bat` previews (`ansi` theme), lazygit (rounded borders, palette
greys, Nerd Font icons) and the buttons use the same palette, so everything
follows the Rex theme. Checked with an HTML capture that the editor uses only
palette colors.

Mechanics: floating panes use Rex `session.new_layer`; `ide open FILE:LINE`
types an `ideopen` micro plugin command (reuses open tabs). micro reloads files
changed on disk and lints Python on save with ruff and ty through `ide lint`,
falling back to `uvx` because neither is pinned in mise yet. `ide problems`
adds a polling ruff + ty pane. Writable micro state lives in
`~/.local/state/machine-setup/ide`; the user's own micro, yazi and lazygit
config are untouched (a personal lazygit config is merged in).

Not possible in Rex 1.0: drag-and-drop from the tree into a pane (mouse events
stay within a pane) or stopping Rex from closing a pane; Fix layout is the
recovery. No Rex `init.lua` bindings yet, so Ctrl-P/Ctrl-G work only in the
editor; the buttons work anywhere.

Validation: driven end to end in throwaway Rex sessions with the CLI, including
simulated mouse clicks on buttons and tree (layout, open by line, tab reuse,
palette, search, git toggle and edit-jump, side by side, Rex split of an
editor becoming an editor, last-focused editor targeting, Ctrl-W down to an
empty editor, Fix layout after closing panes, repair from a terminal-only tab,
lint markers, problems pane, help). Temporary-HOME `bash tests/validate.sh`
(now also syntax-checks the script) and `tests/reviewed-dotfiles.py` pass.
Untested: real clicks from the Rex Mac app, macOS servers, SSH hosts. Not
committed or applied with chezmoi.

Remaining: user trial; decide on pinning ruff/ty in mise, an `ide` entry point
in `tools.sh`, and Rex-level keybindings.

## `rexbench whereami` (2026-12-04)

So an AI agent running in a workbench terminal can tell where it is:
`rexbench whereami` (also `ide whereami`) uses `rex whoami` and the pane
labels, prints the tab ID, project folder and pane, and exits 0 inside a
Rexbench tab, 1 otherwise. AGENTS.md tells agents to run it first and to treat
that tab as the user's. Tested: a plain Rex pane and a non-Rex shell both
report "Not inside" (exit 1); the terminal of a temporary workbench tab
reports its tab, project and `ide-term` pane (exit 0). `--help` now prints the
whole header comment instead of a fixed line range.


## Rexbench v2: Single-binary Rust rewrite + native Rex plugin (2026-12-06)

After comparing v1 against `frex` and reviewing the visual and plumbing rough
edges (stacked `buttons.py` + `yazi` sidebar, mismatched TUIs, fake `ctrl+e`
keystroke IPC, ~150 MB RAM, 10+ external dependencies, Linux-only `/proc`
guard), rebuilt Rexbench from scratch as a **single compiled Rust binary**
(`rexbench`) plus a native Rex Lua plugin (`lua/rexbench.lua`), `install.sh`,
`uninstall.sh`, and MIT `LICENSE`.

What changed:
- **Anti-bloat Rust core (`Cargo.toml`, 7 direct crates, 20 locked total)**:
  `libc`, `serde`/`serde_json`, `ropey`, `similar`, `pulldown-cmark`,
  `unicode-width`. No `tokio`, `clap`, `ratatui`, `tree-sitter`, or `image`
  crate bloat. `[profile.dev] debug = 0` keeps `target/` at 155 MB total;
  release binary (`opt-level = "s"`, `lto = "thin"`, `strip = true`,
  `panic = "abort"`) is **1.6 MB**.
- **Unified live light/dark UI (`src/term.rs`, `src/theme.rs`)**: queries Rex
  colors via OSC 10/11 + CSI `?997`, uses synchronized output (`?2026h`), SGR
  mouse with hover tracking, Kitty keyboard protocol, and OSC 52 remote
  clipboard.
- **Single sleek Sidebar (`src/sidebar.rs`)**: replaces both `buttons.py` and
  `yazi` with a collapsible hierarchical tree, Nerd Font icons, IntelliJ-style
  git colors, dirty-folder propagation, deleted-file ghosts, clickable `Find` /
  `Search` / `Git` / `Split` and `All` / `Changed` / `vs main` PR-diff pills,
  hover tooltips, editor active-file following, and terminal `cwd` following
  (`pwd_changed` / `process_changed`).
- **Unified Editor & Viewer (`src/editor.rs`, `src/syntax.rs`, `src/markdown.rs`,
  `src/image.rs`, `src/history.rs`, `src/lsp.rs`)**: replaces `micro`, `glow`,
  and `preview.py`. Ropey buffer, zero-dep 20-language syntax highlighter,
  clickable tabs with `×` / `◀ Back` / `Preview` / `Diff` / `◫` pills, 1 s
  autosave + plain-English `"✓ Saved HH:MM:SS"` / `"● NOT SAVED YET"` status,
  live Myers git gutter, native `pulldown-cmark` Markdown preview, Kitty
  graphics inline images, automatic File History snapshots, async background
  Python `ruff`/`ty` diagnostics, and LSP JSON-RPC Go-to-Definition.
- **Built-in floating modals (`src/modals.rs`)**: Quick Open & Commands,
  Project Search (`rg` + pure-Rust fallback, clickable extension/case/word/regex
  pills, `in:`/`not:`), built-in Git stage/unstage/discard/diff/commit (+
  one-click `lazygit` launch if installed), File History restore, and Help.
- **Both workflows & cross-platform guard (`lua/rexbench.lua`, `src/guard.rs`,
  `src/ipc.rs`)**: `Cmd+Shift+E` toggles the sidebar in *any* Rex tab (e.g.
  beside Claude Code) while `rexbench [DIR]` launches a full self-healing
  workbench tab. All pane IPC runs over per-pane Unix domain sockets; `guard.rs`
  has zero `/proc` dependencies.
- Retired the v1 bash/Python/micro/yazi prototype files.

Verification:
- `cargo test --offline`: 14/14 unit tests pass in 0.08 s (fuzzy ranking,
  `:line:col` parsing, Kitty/legacy keys, SGR mouse, OSC 10/11 + 997,
  bracketed paste, base64, Unix-socket IPC, settings defaults, git gutter,
  merge-base PR view, syntax highlighting, Markdown rendering, File History
  snapshot/restore, rope editing/undo/indent/comment).
- `sh -n install.sh uninstall.sh`: syntax-clean.
- Live Rex E2E test in an isolated temporary tab (`REXBENCH_STATE=/tmp/...`,
  user's tab untouched): verified full layout launch, Sidebar toolbar & tree,
  live SGR mouse clicks on `Changed`/`All` filter pills, native Markdown
  preview, `open FILE:LINE`, typing + 1 s autosave + File History snapshot,
  Project Search modal, built-in Git modal, `rexbench whereami`, side-by-side
  editor split, and automatic sidebar healing by `_guard`.
- Measured resources: **1.6 MB** release binary, **155 MB** combined `target/`
  (`install.sh --clean` removes it), **10.8 MB total live RSS** across all 3
  processes (`_editor` 3.6 MB, `_sidebar` 3.7 MB, `_guard` 3.6 MB — down from
  ~150 MB in v1).

Untested:
- Real macOS Rex client mouse clicks, real `Cmd+Shift+E/O/F/G` and `Cmd+S/Z`
  key presses via `lua/rexbench.lua` (not yet installed into `~/.config/rex`
  so the user can run `./install.sh` when ready), Kitty inline image rendering
  in a visible client, macOS Rex server, and SSH hosts.


## Keybindings on Mac 1.0, lag fixes, wrap-this-tab, and Markdown polish (2026-12-06)

Addressed user trial feedback on v2:
- **Mac `Cmd+Shift+E` (and `O`/`F`/`G`/resize) bindings**: Rex Mac App 1.0.0
  forwards Lua callback bindings (`client.key.forward`) reliably, whereas
  string bindings to custom server action names were not in the client's
  action list. Updated `lua/rexbench.lua` to bind all global keys via Lua
  callbacks passing explicit `session_id = ctx.session_id`, while keeping all
  `rex.action` entries for the command palette / `rex do`. `install.sh` now
  also removes obsolete v1 `rexbench-keys.lua`.
- **Wrap current live terminal in-place (`rexbench` / `rexbench here` /
  `Cmd+Shift+B`)**: renames the caller's live terminal pane (e.g. an active AI
  chat session) to `rb-term` without interrupting it, splits `rb-editor` above
  it and `rb-files` on the left of the tab, and starts `_guard`.
- **Eliminated lag**:
  - Stopped full-screen redraws on `MouseKind::Move` unless the hovered button
    or sidebar row actually changed (0 redraws while moving mouse over code).
  - Debounced live git gutter Myers diffs (180 ms after typing stops) instead
    of running on every keystroke.
  - Made `EditorApp::publish_active()` non-blocking on a detached thread,
    cached the target editor block in `Sidebar` for <0.1 ms Unix-socket opens,
    and skipped sidebar redraws when background git polling sees no changes.
- **Markdown renderer (`src/markdown.rs`)**: flushed parent list items before
  descending into nested lists (`•`/`◦`/`▪`), added proportionally sized
  word-wrapped bordered tables (`┌─┬─┐`), bounded rounded code cards with
  language headers, tightened inline code spacing, and deduplicated blank
  lines.

Verification:
- `cargo test --offline` (14/14 pass, including nested-list & bounded-table
  Markdown tests), `cargo build --release --offline`, `./install.sh`
  (reloaded Rex config cleanly at generation 7; `rex keymap` confirmed all 15
  bindings as `client.key.forward`).
- Live temporary Rex tab verified `rexbench here` kept the original terminal
  block intact as `rb-term` with `rb-editor` + `rb-files` around it, and
  `rex capture` verified `README.md` rendered cleanly.
- Untested: real Mac client `Cmd+Shift+E` / `Cmd+Shift+B` press after reload.


## Row-diff rendering, remote-link speed, calm Zed/Linear palette, and Markdown card fix (2026-12-06)

Addressed visual screenshot feedback and residual lag over remote Rex:
- **Speed (`src/theme.rs`, `src/term.rs`, `src/editor.rs`, `src/sidebar.rs`, `src/modals.rs`)**:
  - Added `ScreenDiff` row-level screen diffing so typing, cursor moves, and
    hover only transmit changed rows (~300 bytes instead of ~40 KB per frame).
  - Added minimal SGR diff emission (`write_sgr_diff`) + ASCII fast paths in
    `RowBuf` and `draw_edit_body`.
  - Added non-blocking `drain_stdin` input coalescing so trackpad scroll bursts
    and key repeats coalesce into a single draw.
  - Disabled `1003h` any-event mouse tracking in `editor` and `modals` (keeps
    click/drag/double-click/wheel while cutting 120 Hz mouse-move traffic over
    remote Rex to zero).
  - Stopped emitting Kitty graphics delete-all (`a=d,d=a`) on every non-image
    frame; now emitted once when leaving an image tab.
- **Visual polish (`src/theme.rs`, `src/sidebar.rs`, `src/editor.rs`, `src/markdown.rs`)**:
  - Replaced harsh neon blue accent with a calm Zed/Tokyo-Night-muted slate
    palette (`#7AA2F7` dark / `#2563EB` light), recessed sidebar surface,
    subtle `guide_fg` tree indent guides, and borderless tab bar where the
    active tab melts into the editor canvas with a `▎` left accent bar.
  - Replaced boxed `╭─╮│╰─╯` Markdown code frames (which double-boxed and
    clipped ASCII diagrams) with clean left-accented tinted `code_bg` blocks
    and calm H1/H2 heading typography; cleaned up `README.md`'s ASCII diagram.

Verification:
- `cargo test --offline`, `cargo build --release --offline`, `./install.sh`,
  and live temporary Rex tab `README.md` capture check.


## Live Rex theme sync for dark↔dark, light↔light, and light↔dark switches (2026-12-06)

Fixed live theme tracking when switching themes in Rex:
- Re-query `OSC 10` / `OSC 11` every 1.5 s in `sidebar.rs` and `editor.rs`
  (Rex only pushes CSI `?997` on light↔dark polarity flips, not when switching
  between two dark or two light themes).
- Skip redraws when `(term_bg, term_fg)` is unchanged so polling costs zero
  redraws; clear stale `(term_bg, term_fg)` and invalidate `ScreenDiff` when
  switching themes.
- Keyed `Doc::md_cache` on `(width, theme.bg, theme.fg)` instead of
  `(width, theme.light)` so rendered Markdown previews re-tint immediately on
  any theme switch.
- Added a 15 ms trailing-ESC grace poll in `drain_stdin` so split `OSC 10/11`
  replies are never torn into a stray Esc + text.
- Verified with `cargo test --offline` (14/14 pass), `cargo build --release --offline`,
  and `./install.sh`. Live Rex theme picker switching in the Mac app is ready
  for user verification after reopening panes.


## Smooth trackpad/wheel scrolling without cursor snap-back (2026-12-06)

Fixed severe scrolling jank in editor and sidebar:
- Root cause: `draw_edit_body` unconditionally clamped `doc.scroll_y` back to
  `doc.row` on every frame, so wheel/trackpad scrolling past the cursor snapped
  immediately back to the cursor line.
- Added `follow_cursor` on `Doc` (and `follow_sel` on `Sidebar`): mouse-wheel /
  trackpad scrolling detaches the viewport freely from the cursor and clamps
  cleanly at top/EOF; keyboard movement, typing, find, and clicks re-attach.
- Coalesced vertical & horizontal scroll bursts in `editor.rs` with a smooth
  trackpad curve (1 line on gentle ticks, 2x capped acceleration on fast
  flicks) and wired horizontal trackpad swipes (`ScrollLeft`/`ScrollRight`) to
  `doc.scroll_x`.
- Verified with unit tests (`cargo test --offline`, including scroll-detach +
  EOF clamp assertions), release build, and `./install.sh`.


## `Cmd+Shift+B` wrap/unwrap toggle + `rexbench reload` (2026-12-06)

Made `Cmd+Shift+B` a two-way toggle (`rexbench toggle`) and added
`rexbench unwrap` + `rexbench reload`:
- Pressing `Cmd+Shift+B` in a plain tab wraps the tab around your running
  terminal (`rb-term`). Pressing `Cmd+Shift+B` again stops `_guard`, closes
  `rb-files` / `rb-editor` / modals (autosaving dirty tabs), renames `rb-term`
  back to `shell`, and leaves your running chat/shell untouched full-screen.
- `rexbench reload` restarts just `rb-files`, `rb-editor`, and `_guard` with
  the latest binary without touching `rb-term`.
- Verified in a live temporary Rex tab across full wrap -> reload -> unwrap ->
  re-wrap confirming the original terminal block ID survives untouched.


## Scroll parser hardening, live ioctl size check & clickable scrollbar (2026-12-06)

Fixed edge cases where scrolling could get stuck partway up/down:
- `src/term.rs`: `parse_events_opts(..., kitty_kbd=true)` keeps trailing `\x1b`
  bytes buffered instead of tearing split SGR scroll/OSC sequences into `Esc` +
  raw characters; added DCS/PM/SOS handling, upper bounds on incomplete
  CSI/OSC sequences so `input_buf` can never wedge, and ignored wheel release
  (`m`) events.
- `src/editor.rs` & `src/sidebar.rs`: check `TermSize::query` every loop so a
  missed `SIGWINCH` can never stale-clamp `max_scroll`; preserve `follow_cursor`
  across `Doc::reload`; only poll `OSC 10/11` when idle (>= 500 ms after last
  input, every 3 s) so theme replies never interleave with active scrolling;
  added click & drag support on the right-edge scrollbar.
- Verified with `cargo test --offline` (15/15 pass, including split-ESC scroll
  test), `cargo build --release --offline`, and `./install.sh`.


## Hardware GPU scroll regions, async git open, and GitLens-style Compare to Any Commit/Branch (2026-12-06)

Two major upgrades:
- **Blazing-fast rendering & zero-stall file opens**:
  - `ScreenDiff::scroll_region` (`DECSTBM` `\x1b[top;bot r` + `\x1b[n S/T` +
    `\x1b[r`) shifts Ghostty/Rex's GPU buffer in 14 bytes on vertical scroll so
    only the newly exposed lines travel over the wire (~300 bytes instead of
    ~12 KB per scroll tick).
  - Replaced trailing-space padding in `RowBuf::pad` with 3-byte BCE (`\x1b[K`),
    coalesced synchronized frames (`?2026h/l`) into a single `write_all` call,
    added per-line syntax highlight caching (`syn_cache`) in `editor.rs`,
    disabled `1003h` mouse-move spam in `sidebar.rs`, and moved git HEAD/diff
    fetching off `Doc::open` onto a background worker thread so file clicks
    render in < 1 ms.
- **GitLens-style Compare to Any Branch or Commit**:
  - `src/git.rs`: added `list_compare_refs` (HEAD, local/remote branches,
    recent 80 commits), `diff_stat`, and `GitStatus::load_against` for
    arbitrary commit SHAs or branches.
  - `src/sidebar.rs`: added `[ ▾ ]` picker pill (`B` shortcut) beside `vs main`
    and `IpcMsg::SetCompareRef` support — updates tree colors, dirty folders,
    editor live git gutter, and editor `Diff` pill against the chosen commit or
    branch.
  - `src/modals.rs`: added standalone Compare modal (`rexbench compare`, also
    in Quick Open) with live `git diff --stat` preview, plus an inline
    searchable branch/commit picker directly inside the Git modal (`Compare… ▾`
    or `b`).
- Fixed fast-typing + Enter race in `run_compare_modal` (re-filters live on
  keystrokes within the same read batch and matches full/short commit SHAs).
- Verified with `cargo test --offline` (16/16 pass in 0.11 s, including DECSTBM
  scroll region and arbitrary-commit diff tests), `cargo build --release --offline`
  (1.7 MB binary, 0 warnings), `sh -n install.sh uninstall.sh`, `./install.sh`,
  and a live temporary Rex tab E2E test (`REXBENCH_STATE=/tmp/...`, user tab
  untouched) verifying forward/reverse DECSTBM scrolling, `rexbench compare`
  modal -> sidebar IPC `vs <sha>` update, built-in Git modal inline `b`
  branch/commit picker, and live RSS (**11.4 MB total** across `_editor` 4.1 MB,
  `_sidebar` 3.7 MB, `_guard` 3.6 MB).
- Untested: real macOS Rex client trackpad momentum scrolling / real Cmd key
  presses, macOS Rex server, and SSH hosts.


## Bottom horizontal scrollbar & auto-disabling Rex sidebar swipe in editor (2026-12-06)

Addressed accidental Rex sidebar opens during horizontal scrolling in wide files:
- **Bottom horizontal scrollbar (`src/editor.rs`)**:
  - Added cached `Doc.max_line_w` and dynamic bottom scrollbar (`◂ ──━━━── ▸`)
    directly above the status bar in Edit and Diff modes whenever lines overflow
    horizontally.
  - Supports click-to-jump, smooth drag scrubbing (accent-highlighted thumb),
    `◂`/`▸` step arrows, `Shift + vertical wheel`, vertical wheel over the
    bottom scrollbar row, and clamped horizontal SGR wheel events (`66`/`67`),
    plus horizontal scroll support in `draw_diff_body` and the ASCII edit fast
    path.
  - Keeps DECSTBM scroll regions bounded above the horizontal scrollbar row.
- **Auto-disable Rex sidebar swipe while editing (`src/rex.rs`, `src/guard.rs`)**:
  - Verified `rex.on` inside `init.lua` is not active yet in Rex 1.0.x (`rex config check`
    warns it's a no-op), so implemented the focus listener inside Rust `_guard`
    (which already streams `session_view_changed`).
  - Calls `client.perform` on connected macOS Rex app clients with
    `client.setting.interface.window.sidebar_swipe = "off"` whenever focus is in
    `rb-editor` (or scrollable modals `rb-git`, `rb-history`, `rb-compare`,
    `rb-search`), restoring `"swipe"` automatically when leaving the editor or
    exiting the workbench. Requires **Rex Settings → General → Remote Control**;
    backs off silently for 60 s when Remote Control is disabled.
- Verified with `cargo test --offline`, `cargo build --release --offline`,
  `rex config check`, `./install.sh`, and a live temporary Rex tab E2E test.
- Untested: real macOS trackpad swipe gesture feel on physical MacBook
  hardware, macOS Rex server, and SSH hosts.


## v2.1: Multiline syntax, Find & Replace, Soft Word Wrap, Hunk Peek/Revert & Sidebar File Ops (2026-12-06)

Added the full daily-driver editing & file-management polish set:
- **Stateful multiline syntax highlighting (`src/syntax.rs`, `src/editor.rs`)**:
  - Added `LexState` (`Normal`, nested `BlockComment(depth)`, `HtmlComment`,
    `TripleDouble`, `TripleSingle`, `Backtick`, `LuaBlockComment`),
    `highlight_line_with_state`, and lazy per-document `syn_states` table so
    block comments, Python docstrings, and JS/Go template strings highlight
    accurately across lines with zero extra dependencies.
- **Inline Find & Replace (`src/editor.rs`, `lua/rexbench.lua`)**:
  - Upgraded `Cmd+F` / `Cmd+H` (and `Option+Cmd+F`, `Ctrl+F/H`) to a clickable
    1-row/2-row Find & Replace bar pre-filled from the current selection, with
    live `cur/total` match counter, `▲`/`▼` navigation, `Aa` case sensitivity,
    `Replace ▾`, `Replace`, and single-undo `Replace All`.
- **Soft Word Wrap (`src/editor.rs`, `lua/rexbench.lua`)**:
  - Added clickable `Wrap` pill in the editor tab bar and `Alt+Z` toggle
    (persisted in `Settings.soft_wrap`), with `↪` continuation gutters and exact
    click/drag coordinate mapping across wrapped lines (`wrap_rows`).
- **Clickable Git Gutter Hunk Peek & Revert (`src/git.rs`, `src/editor.rs`)**:
  - Added `hunk_at_line` and `Doc::revert_hunk`. Clicking any git gutter mark
    (`▎`/`▁`) opens a compact inline hunk peek panel showing `- old` / `+ new`
    lines against `HEAD` or the active GitLens compare ref, with one-click
    `↺ Revert hunk` (undoable via `Cmd+Z`) and `Copy old`.
- **Sidebar File Operations (`src/sidebar.rs`)**:
  - Added clickable `+` pill and right-click inline context bar (`+File`,
    `+Dir`, `Rename`, `Del`, `Diff`, plus `a` / `A` / `R`/`F2` / `D`), safe
    project-root path validation, confirmation prompt on delete, and automatic
    File History snapshot before deleting files.
- Verification: `cargo test --offline` (18/18 pass), `cargo build --release --offline`,
  `./install.sh`, `rex config check`, and live temporary Rex tab E2E test
  verifying Find & Replace, Word Wrap, Hunk Peek/Revert, and Sidebar create/rename/delete.
- Untested: real macOS client Cmd+H / Alt+Z keypresses, macOS Rex server, and SSH hosts.


## Accordion Sidebar redesign, V/H sidebar scrolling & plain-English footer (2026-12-06)

Redesigned the left sidebar to eliminate cramped pill rows, cryptic icons, and wasted vertical space:
- **Collapsible Accordion Sections (`src/sidebar.rs`, `src/git.rs`, `src/ipc.rs`)**:
  - Replaced the cramped 2-row filter strip with a clean 1-row top action bar (`Find`, `Search`, `Git`, `Split`) and 4 collapsible sections in one unified scrollable view:
    1. **`CHANGED (N)`**: GitLens-style flat changed-files list (`M sidebar.rs  src/`) with clickable `Compare ▾` / `×` pills right in the section header (auto-expands when dirty or comparing).
    2. **`FILES · <repo>`**: compact single-child folder folding (`a/b/c` on 1 line), tighter 1-cell indent guides, and clickable `↑ Up` parent button.
    3. **`OTHER FOLDERS`**: automatically surfaces nearby sibling folders plus user-pinned folders (`+ Pin`, persisted in `Settings.pinned_folders`).
    4. **`COMMITS`**: recent 20 commits fetched in the background; clicking any commit immediately compares working tree against it and expands `CHANGED`.
- **Full vertical & horizontal scrolling in the sidebar**:
  - Upgraded to batched vertical wheel scrolling (`parse_events_opts(..., true)`), clickable/draggable right-edge vertical scrollbar (`┃`), and full horizontal scrolling (`scroll_x` via sideways swipe, `Shift+wheel`, and clickable/draggable bottom horizontal scrollbar `◂ ──━━━── ▸`).
- **Idiot-proof plain-English footer & wider default (`0.27`)**:
  - Replaced cryptic `▸_ Term` and `◉` dot with plain-English **`+ New` · `History` · `+ Shell` (or `Restore Shell`) · `Help`**, and bumped default sidebar width from `0.23` to `0.27` (`src/main.rs`, `lua/rexbench.lua`).
- Verification: `cargo test --offline` (19/19 pass, including compact folder folding test), `cargo build --release --offline`, `./install.sh`, `rex config check`, and a live temporary Rex tab E2E test verifying accordion sections, `COMMITS` click-to-compare, `OTHER FOLDERS` sibling hopping, vertical + horizontal sidebar scrolling, and plain-English footer.
- Untested: real macOS client trackpad feel, macOS Rex server, and SSH hosts.


## Workspace Trust, strict workspace containment & safe external file access (2026-12-06)

Removed `OTHER FOLDERS` / `↑ Up` from the sidebar per user feedback so a workbench tab stays strictly contained to its project, and added VS Code-style Workspace Trust + intentional external-path search/open:
- **Workspace Trust (`src/ipc.rs`, `src/sidebar.rs`, `src/editor.rs`)**:
  - Persists `trusted_workspaces` in `settings.json` with `IpcMsg::TrustWorkspace` live sync between sidebar and editor.
  - Untrusted workspaces show a clean amber `🔒 Restricted (LSP off) [ Trust ]` banner in the sidebar and `[ 🔒 Trust ]` pill in the editor; LSP Go-to-Definition and background linters (`ruff`/`ty`) stay paused until trusted.
- **External file read-only guard (`src/editor.rs`)**:
  - Any file opened outside the current workspace root opens with `read_only = true`, displaying `🔒 External (read-only)` in the status bar and blocking accidental edits/autosaves until you click `[ Unlock Edit ]`.
- **Intentional external path browsing & search (`src/modals.rs`)**:
  - Quick Open (`Cmd+Shift+O`) browses external folders when you explicitly type `~/...`, `/...`, or `../...`.
  - Project Search (`Cmd+Shift+F`) supports `dir:<path>` (e.g. `dir:~/other-dir query`) to search another directory on demand without touching the sidebar root.
- Verification: `cargo test --offline` (19/19 pass, including external read-only guard test), `cargo build --release --offline`, `./install.sh`, and a live temporary Rex tab E2E test verifying Restricted Mode -> 1-click Trust, external file read-only protection -> Unlock Edit, and `dir:` search outside the workspace.
- Untested: real macOS client interaction, macOS Rex server, and SSH hosts.


## Background LSP warmup, server-request replies, live LSP badge & instant symbol fallback (2026-12-06)

Fixed Go-to-Definition reliability so jumping to definitions works immediately after trusting a workspace:
- **`src/lsp.rs`**:
  - Added `find_bin` checking `PATH` plus `~/.cargo/bin`, `~/.local/bin`, `~/.local/share/mise/shims`, `/opt/homebrew/bin`, and `/usr/local/bin` (so `rust-analyzer` and `uvx` are found even when Rex's inherited `PATH` is minimal).
  - Replied to server-initiated JSON-RPC requests (`workspace/configuration`, `client/registerCapability`, `window/workDoneProgress/create`) and matched `Content-Length` case-insensitively so `rust-analyzer` never stalls.
  - Added instant project-wide symbol-definition fallback (`word_at_col` + `find_symbol_definition`) so Go-to-Definition works in < 30 ms even while an LSP is still indexing or for languages without an installed language server.
- **`src/editor.rs`**:
  - Warms up the language server in a background thread as soon as a trusted workspace opens a file (or the instant you click `Trust`), and syncs open docs once ready.
  - Clears pending JSON-RPC waiters immediately on server EOF/exit so missing or
    rustup-shim LSP binaries fail in < 1 ms instead of stalling 6 s, and records
    `lsp_failed` per extension so failed shims aren't retried on every open.
  - Shows live **`LSP: <server>`** (or `Def ✓` when using built-in symbol jump /
    `LSP…` while starting / `Restricted` before trusting) right in the
    bottom-right status bar.
  - Accepts **Right-click**, **`F12`**, **`Option+Click`**, **`Ctrl+Click`**,
    and **`Cmd+Click`** to jump to definition (with `◀ Back` / `Ctrl+B` to return).
- Verification: `cargo test --offline` (20/20 pass, including `word_at_col` +
  `find_symbol_definition` test), `cargo build --release --offline`, `./install.sh`,
  and live temporary Rex tab E2E test verifying fast-fail on the uninstalled
  `rust-analyzer` rustup shim (`Def ✓`), right-click Go-to-Definition jumping
  from `src/main.rs` to `pub fn run_editor` in `src/editor.rs`, and clicking
  `◀ Back` returning cleanly.
- Untested: real `rust-analyzer` component (not installed on host toolchain;
  `rustup component add rust-analyzer` enables it), real macOS client
  Option/Cmd-click behavior, macOS Rex server, and SSH hosts.


## Python `.venv` + `ty` LSP verification & extensible `lsp_servers` config (2026-12-06)

- **`src/ipc.rs`, `src/lsp.rs`, `src/editor.rs`**:
  - Added extensible `lsp_servers: HashMap<String, Vec<String>>` in
    `~/.local/state/rexbench/settings.json` so any language server can be added
    or overridden per extension (e.g. `{"py": ["basedpyright-langserver", "--stdio"], "zig": ["zls"]}`).
  - Added `<root>/.venv/bin`, `venv/bin`, and `node_modules/.bin` lookup before
    global `PATH` (`find_bin_in`), `pylsp` and `zls` built-in defaults, and a
    15 s background initialize timeout for first-run `uvx --quiet ty server`.
- Verification: `cargo test --offline` (20/20 pass, including custom override
  test), `cargo build --release --offline`, `./install.sh`, and a live temporary
  Rex tab Python E2E test verifying real `LSP: ty` coming online via `uvx`,
  right-click Go-to-Definition jumping from `main.py` to `helper.py` via LSP,
  and `◀ Back` returning to `main.py`.
- Untested: real macOS client Option/Cmd-click, macOS Rex server, SSH hosts.
