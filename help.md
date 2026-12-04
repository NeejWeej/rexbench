# Baby Rex help

Click **Help** again (or press F1 in the editor) to hide this; it stays where you left it. **q** closes it.

## Use the buttons (top left)

The buttons come in two groups. Click a group's title (**▾ TOOLS**,
**▾ VIEW**) to fold it away; the file tree gets the space. Click it again to
bring the buttons back.

**TOOLS**: things you do

| Button | Does |
|---|---|
| **Open file** | Type part of a file name, press Enter |
| **Search text** | Search inside all files, Enter jumps to the line. Click the file types (●.py, ●.md, ...) or Match-case / Whole-word / Regex at the top to filter. Add `in:docs/` or `in:*.py` to search only there, `not:tests/` to skip |
| **Git changes** | See what changed. Click a file to see its diff. **e** opens it in the editor. Click **Git changes** again to hide |
| **File history** | Earlier versions of the file you're editing, newest first, with what changed. Enter puts the file back to that version; what you had is kept in the list too, so you can undo the undo |
| **Preview Markdown** | Shows the Markdown file you're editing, nicely rendered, in a pane on the right. It updates when the file is saved. Click again to close it. Inside it: scroll with the mouse or arrows, **q** closes |
| **Go to definition** | Jump to where the name under the cursor is defined (Python). Also: right-click or Ctrl-click a name, or F12 |
| **◀ Back** | Return to where you were before the jump. It lights up and says where it goes, e.g. `◀ Back to main.py:5`. Also: **Ctrl-B** |
| **Help** | Show or hide this page |

**VIEW**: how the workbench is laid out

| Button | Does |
|---|---|
| **Side by side** | Splits the editor in two. Click a side, then open a file: it goes there |
| **Move tab to new pane** | Takes the file you're looking at out of the editor's tabs and opens it in its own pane on the right |
| **Tree follows file** | **● on**: the file tree jumps to the file you're editing. **○ off**: the tree goes back to the project folder and stays wherever you browse. Click to switch |
| **New terminal** | Another terminal next to the first one |
| **Bring back closed panes** | Closed the terminal (or anything else)? This puts back what's missing and leaves everything else where it is. When the terminal is closed it lights up as **Bring back terminal** |

## Files (left)

Click a file to open it. Click a folder to go in. Click the narrow column on
the far left to go back up.

**Too narrow?** Drag the line between the two columns left or right (look for
the thicker grip in its middle; it lights up yellow with "⟷ drag" when the
mouse is on it). The width is remembered. Drag the border between any two panes (for example
above the file tree) to resize the panes themselves.

## Editor (right)

Works like a normal editor, and **saves by itself** about a second after you
stop typing. The bottom-left corner always tells you:
**✓ Saved 14:03:22** (what you see is on disk) or **● NOT SAVED YET**.

Changed your mind? **Ctrl-Z** undoes recent typing. For anything older, use
**File history**: just before you start changing a file, a copy of the saved
version is kept (at most every 2 minutes; the last 50 per file).

| Key | Does |
|---|---|
| Ctrl-S | Save now |
| Ctrl-Z / Ctrl-Y | Undo / redo |
| Ctrl-C / Ctrl-X / Ctrl-V | Copy / cut / paste |
| Ctrl-F | Find in this file |
| Ctrl-W | Close this file's tab (the editor itself never closes) |
| Ctrl-P | Same as **Open file** |
| Ctrl-G | Same as **Git changes** |
| Cmd-Shift-F (Mac) / Ctrl-Shift-F | Same as **Search text**, like VS Code. Works anywhere in the workbench |
| Right-click / Ctrl-click a name | Go to its definition |
| Ctrl-B | Go back after jumping (the status bar shows where to) |

Click a tab name at the top of the editor to switch files.

Files that the AI changes reload by themselves. Python files are checked with
ruff and ty when saved; problem lines get `>>` in the margin.

## Terminal (bottom)

A normal shell. Run `claude` or anything else here.
`ide open FILE:LINE` opens a file in the editor from here.

## If you get lost

You can't really break it: if the buttons, the file tree or the editor get
closed, they come back by themselves within a couple of seconds.

Pop-ups (Open file, Search, Git, Help) close with **Esc** or **q**; just click
their button to open them again.

Closed the terminal? Click **Bring back terminal** (it lights up). Still looks
wrong? Click **Bring back closed panes**. If you can't find the workbench at
all, check the other Rex tabs, or type `ide` in any terminal to open a new one.
