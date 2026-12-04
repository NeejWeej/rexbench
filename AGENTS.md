# Rexbench

A VS Code-style workbench built from Rex panes
(micro, yazi, fzf, lazygit, glow). Read [README.md](README.md) and the latest
sections of [docs/HISTORY.md](docs/HISTORY.md) before changing anything, and
add a short entry to HISTORY.md for each change: what, why, how it was
verified, and what is untested.

The usual setup is the README's "Work on Rexbench itself": the user runs you
in the terminal pane of a Rexbench tab opened on this repository. **Start by
running `rexbench whereami`** (or `ide whereami`). It exits 0 inside a
workbench and prints the tab ID: that tab is the user's, so never close it or
restart its panes for a test. Your edits change the workbench they are using,
so test in a separate temporary tab and tell them when a change needs a pane
restart or a new tab to show up.

## Who it's for

- Dead simple and hard to break. Prefer a clickable button to a shortcut.
  Every shortcut must be a plain Ctrl or F key, or Cmd via Rex config:
  **never Alt/Option** (on a Mac it types characters into files).
- The mental model is VS Code: panes, tabs, side by side, a terminal for AI
  CLIs. Match it rather than teaching micro or yazi concepts.
- Anything closable will get closed, so make it come back or easy to restore.
- Show state in plain words (saved / not saved, where Back goes, what's
  missing).
- Looks matter. Use 256-color palette indexes, never hex or truecolor, so Rex's
  theme recolors everything consistently.

## Map

- `rexbench`: the bash entry point. Builds the layout (`ensure_layout`), runs
  every pane program (`_editor`, `_tree`, `_buttons`, pop-ups), and handles
  commands like `open`, `grep`, `preview` and `history`. Labels its panes
  `ide-*`.
- `guard.py`: one per tab. Follows `rex events`; records the focused editor,
  turns a plain shell split off an editor into an editor, heals closed
  buttons/tree/editor, removes duplicates, and stops orphaned pane programs.
- `buttons.py`: the clickable TOOLS/VIEW column. It fits its own height.
- `preview.py`: Markdown preview. It restarts glow on resize, because glow's
  viewer goes blank after one.
- `micro/plug/ide/ide.lua`: editor glue (open, back stack, saved status, file
  history copies, current file for the tree).
- `micro/plug/lsp/`: vendored micro-plugin-lsp (MIT). Patches are marked
  "rexbench patch"; keep VENDORED.md current.
- `yazi/`: single-click open, a draggable column divider (hover, grip, saved
  width).
- `rex/rexbench-keys.lua`: Cmd/Ctrl-Shift-F. It acts only in `ide-*` panes.
- Per-user state lives in `~/.local/state/rexbench`: a `bin/` symlink, focus,
  current, back, root, history, preview, missing, folded and tree-ratio.

## Testing rules

- Validate with `bash -n rexbench` and `python3 -m py_compile *.py` (then
  delete `__pycache__`).
- Then drive real Rex: open a **temporary** workbench tab on a scratch
  project, act on it with `rex send`, `send-key`, `block call ... write` (SGR
  mouse) and `capture`, and close it afterwards.
- **Never** act on the user's own workbench tab or files without saying so.
  Before restarting their panes, check that no editor shows "NOT SAVED" and
  that no job runs in their terminal.
- Find the test tab by its label, not `active_window_id`: the user switches
  tabs while tests run.
- State files are shared with the user's tabs (folded groups, tree width,
  history). Restore or delete anything a test changed.
- A tab no client is viewing reports a fake 80x24 size for every pane, so
  sizing behaviour needs the real client to confirm it.
- Don't use `pkill -f` or `pgrep -f` patterns that match your own shell's
  command line.
- Say plainly what was tested, what was only simulated (synthetic mouse
  events, `rex do` for key handlers) and what is untested (macOS server,
  SSH hosts, real trackpad).

## Rex and tool gotchas

- Panes made via the API or Lua get the Rex server's PATH and working
  directory (usually `~`), not the user's. Pass PATH, and use the tab's saved
  project root.
- `rex split -b` takes only blocks. To split a group of panes, use
  `session.new_split` with a split ID as `anchor_id`.
- The Rex Mac app keeps closed panes' processes alive for a while (Undo
  Close).
- A floating layer's minimized state appears as `"state":"minimized"` in
  `session.view`.
- Sending `escape ctrl+e` in one `rex send-key` reads as Alt-Ctrl-E in micro.
- micro ships a built-in "ruff" linter, so use other linter names.
- micro autosave doesn't fire `onSave`. Use `onAnyEvent`.
- fzf `click-header` splits words on `--delimiter`. Resolve the clicked word
  from the line and column instead.
- rg reads stdin when it isn't a TTY. Use `</dev/null`.
- yazi takes remote commands via `--client-id` and `ya emit-to`.
  `rt.mgr.ratio` can be changed at runtime.

## Publishing

It's private for now. Keep the repo free of personal paths, hosts, session
IDs, credentials and usernames. Open items before publishing: an install
script, a dependency check, a license for its own code, screenshots, and
testing on a second machine.
