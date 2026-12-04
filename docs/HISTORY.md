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
