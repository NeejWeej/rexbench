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

## Try it

```sh
# once: put the command on your PATH
ln -s ~/src/rexbench/rexbench ~/.local/bin/rexbench

rexbench ~/some/project      # from a terminal inside Rex
```

Optional keys (Cmd/Ctrl-Shift-F for search): copy `rex/rexbench-keys.lua` to
`~/.config/rex/`, add `pcall(require, "rexbench-keys")` to
`~/.config/rex/init.lua`, then run `rex config reload`.

State (file history, focus, settings) lives in `~/.local/state/rexbench`.

## Status

Experimental and private. Before publishing: an install script, a dependency
check, screenshots, a license for Rexbench's own code, and testing on a second
machine. `micro/plug/lsp` is a vendored, patched copy of
[micro-plugin-lsp](https://github.com/AndCake/micro-plugin-lsp) (MIT, see its
LICENSE and VENDORED.md). See [docs/HISTORY.md](docs/HISTORY.md) for how it was
built and what was verified.
