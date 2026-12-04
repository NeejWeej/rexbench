# Rexbench

*A VS Code-style workbench in [Rex](https://superlogical.com). Not affiliated with Superlogical.*

A small VS Code-style workbench built from Rex panes and terminal tools you
probably already have. It's for people who want a file tree, tabs, split
editors, search, git and a terminal for their AI CLI, without learning a modal
editor or remembering many shortcuts. Almost everything is a clickable button.

```
┌ buttons ─┬ editor (micro) ─────────────┐
│ ▾ TOOLS  │                             │
│ ▾ VIEW   │                             │
├ files ───┤                             │
│ (yazi)   ├ terminal ───────────────────┤
│          │ $ claude                    │
└──────────┴─────────────────────────────┘
```

## What it does

- **Files**: click to open; the tree follows the file you're editing (toggle);
  drag the column divider to resize.
- **Editor**: micro, with tabs, side-by-side panes, autosave and a plain
  "✓ Saved / ● NOT SAVED YET" status; **File history** keeps earlier versions
  and can put one back.
- **Search**: Ctrl-P for files, Cmd/Ctrl-Shift-F for text in the project, with
  clickable file-type, case, word and regex filters and `in:`/`not:` paths.
- **Git**: lazygit as a pop-up; open a changed file at the changed line.
- **Python**: ruff and ty lint markers; go to definition (ty language server)
  with right-click, Ctrl-click or F12, and a lit-up **◀ Back** button.
- **Markdown**: live preview to the side.
- **Hard to break**: closed panes come back (the terminal on request), and
  "Bring back closed panes" restores only what's missing.

## Requirements

Rex 1.0 (server and app), micro 2.0.15, yazi 26, fzf ≥ 0.74, fd, ripgrep, jq,
python3. Optional: lazygit, bat, glow, ruff, ty (or uv to fetch them).

Tested only with a Rex server on Linux and the Rex Mac app. Untested: a Rex
server on macOS (closed-pane cleanup uses `/proc`), SSH hosts, other people's
setups. There are no automated tests yet.

## Set up (once)

```sh
# Put the command on your PATH
ln -s ~/src/rexbench/rexbench ~/.local/bin/rexbench
```

Optional: Cmd-Shift-F / Ctrl-Shift-F for search, like VS Code.

```sh
cp ~/src/rexbench/rex/rexbench-keys.lua ~/.config/rex/
echo 'pcall(require, "rexbench-keys")' >> ~/.config/rex/init.lua
rex config reload
```

State (file history, settings) lives in `~/.local/state/rexbench`.

## Use it

1. In any terminal inside Rex, run `rexbench` followed by a project folder:

   ```sh
   rexbench ~/src/my-project
   ```

   A new Rex tab opens with buttons, a file tree, an editor and a terminal.
   Without a folder, it uses the current one.
2. Click things. **Help** (top left, or F1 in the editor) explains every
   button.
3. Use the terminal pane at the bottom for anything: `git`, tests, or an AI
   CLI such as `claude`. `ide open FILE:LINE` opens a file in the editor
   from there.
4. Done? Close the tab. Your files are saved as you type.

Something closed or looks wrong? Click **Bring back closed panes**. Running
`rexbench` again inside a workbench tab repairs that tab instead of opening a
new one.

## Work on Rexbench itself

Rexbench is a good place to work on Rexbench:

1. Open it on its own folder:

   ```sh
   rexbench ~/src/rexbench
   ```

2. In that tab's terminal pane, start a new AI session (for example
   `claude`). It runs in `~/src/rexbench`, so it reads
   [AGENTS.md](AGENTS.md) with the working rules (for example: test in a
   temporary tab, never restart your panes without checking for unsaved
   work) and to run `rexbench whereami` first, which tells it that it is
   inside your workbench and which tab is yours.
3. Ask for changes, try them, and commit as usual.

Things to know:

- **Changes reach new panes, not running ones.** A change shows up when a
  pane restarts or in a new workbench tab. To pick it up everywhere, close
  the tab and run `rexbench` again (files are autosaved).
- **You're editing the tool you're sitting in.** If a change breaks the
  workbench, any plain Rex terminal still works: fix or revert there (for
  example `git -C ~/src/rexbench stash`) and reopen with `rexbench`.
- Each change gets a short entry in [docs/HISTORY.md](docs/HISTORY.md).

## Status

Experimental and private. Before publishing: an install script, a dependency
check, screenshots, a license for Rexbench's own code, and testing on a second
machine. `micro/plug/lsp` is a vendored, patched copy of
[micro-plugin-lsp](https://github.com/AndCake/micro-plugin-lsp) (MIT, see its
LICENSE and VENDORED.md). See [docs/HISTORY.md](docs/HISTORY.md) for how it was
built and what was verified.
