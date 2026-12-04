#!/usr/bin/env python3
"""Clickable button column for the `ide` Rex workbench.

Each button runs `ide <command>` in the background. Uses only the standard
library and plain terminal mouse reporting, so it needs no terminfo entry.

"""

import json
import os
import select
import signal
import subprocess
import sys
import termios
import time
import tty

IDE = os.environ.get("IDE_BIN", "ide")
STATE = os.environ.get("IDE_STATE", "")

# Two groups: things you do, and how the workbench is laid out. Clicking a
# group's header folds it; the pane then shrinks so the file tree gets the room.
SECTIONS = [
    ("tools", "TOOLS", [
        ("Open file", "palette", "Ctrl-P"),
        ("Search text", "grep", "⌘⇧F"),
        ("Git changes", "git", "Ctrl-G"),
        ("File history", "history", ""),
        ("Preview Markdown", "preview", ""),
        ("Go to definition", "def", "F12"),
        ("Go back", "back", "Ctrl-B"),
        ("Help", "help", "F1"),
    ]),
    ("view", "VIEW", [
        ("Side by side", "split", ""),
        ("Move tab to new pane", "popout", ""),
        ("Tree follows file", "follow", ""),
        ("New terminal", "term", ""),
        ("Bring back closed panes", "fix", ""),
    ]),
]

resized = True
window = ""
session = ""
me = ""  # this pane's block ID
folded = set()  # names of folded groups
fitted = False  # sized itself while someone was looking at the tab


def folded_file():
    return os.path.join(STATE, "folded") if STATE else ""


def load_folded():
    try:
        with open(folded_file()) as f:
            return set(f.read().split())
    except OSError:
        return set()


def save_folded():
    if not STATE:
        return
    with open(folded_file(), "w") as f:
        f.write("\n".join(sorted(folded)) + "\n")


def rows_layout():
    """What each screen row shows: ("header", name), ("button", button) or None."""
    rows = []
    for name, _title, buttons in SECTIONS:
        if rows:
            rows.append(None)
        rows.append(("header", name))
        if name not in folded:
            rows.extend(("button", b) for b in buttons)
    return rows


def rex_json(*args):
    try:
        out = subprocess.run(["rex", *args], capture_output=True, text=True,
                             timeout=10).stdout
        return json.loads(out)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None


def fit():
    """Resize this pane to its rows; the file tree below takes the rest."""
    global fitted
    view = rex_json("api", "call", "session.view", json.dumps({"session_id": session}))
    if not view:
        return
    win = next((w for w in view.get("windows", []) if w.get("window_id") == window), {})
    tree = next((b["block_id"] for l in win.get("layers", []) for b in l.get("blocks", [])
                 if b.get("label") == "ide-tree"), None)
    if not tree:
        return
    mine, theirs = rex_json("block", "call", "-b", me, "size"), rex_json("block", "call", "-b", tree, "size")
    if not mine or not theirs:
        return
    # A tab nobody is looking at reports made-up sizes; wait until it's shown.
    fitted = mine.get("owner") is not None
    if not fitted:
        return
    want = len(rows_layout())
    # Pane title bars take rows too, so measure after resizing and correct.
    ratio = None
    for _ in range(4):
        have, total = mine.get("rows", 0), mine.get("rows", 0) + theirs.get("rows", 0)
        if total <= want + 3 or have == want:
            return
        ratio = (want + 0.5) / total if ratio is None else ratio + (want - have) / (total + 2)
        ratio = min(max(ratio, 0.03), 0.9)
        subprocess.run(["rex", "api", "call", "session.resize_pane", json.dumps({
            "session_id": session, "direction": "vertical", "before_block_id": me,
            "after_block_id": tree, "ratio": ratio})], capture_output=True, timeout=10)
        time.sleep(0.3)
        mine, theirs = rex_json("block", "call", "-b", me, "size"), rex_json("block", "call", "-b", tree, "size")
        if not mine or not theirs:
            return
follow = True
missing = ""  # e.g. "terminal"
back = ""  # where Go back would return to, e.g. "main.py:5", or ""


def find_self():
    """This tab's session, window and pane IDs, asked once from Rex."""
    who = rex_json("whoami", "--json") or {}
    return who.get("session_id", ""), who.get("window_id", ""), who.get("block_id", "")


def read_back():
    """Back target of the editor used last in this tab (see ide.lua)."""
    if not STATE or not window:
        return ""
    try:
        with open(os.path.join(STATE, "focus", window.split(":")[-1])) as f:
            editor = f.read().strip()
        with open(os.path.join(STATE, "back", editor.split(":")[-1])) as f:
            depth, _, label = f.read().strip().partition("\t")
    except OSError:
        return ""
    return label if depth.isdigit() and int(depth) > 0 else ""


def read_missing():
    """Closed panes that don't come back by themselves (written by guard.py)."""
    try:
        with open(os.path.join(STATE, "missing", window.split(":")[-1])) as f:
            return f.read().strip()
    except OSError:
        return ""


def read_follow():
    """True unless the Tree follows file button was switched off for this tab."""
    try:
        with open(os.path.join(STATE, "follow", window.split(":")[-1])) as f:
            return f.read().strip() != "off"
    except OSError:
        return True


def on_resize(_signum, _frame):
    global resized
    resized = True


def size():
    try:
        cols, rows = os.get_terminal_size(sys.stdout.fileno())
    except OSError:
        cols, rows = 30, 10
    return cols, rows


def draw(pressed=None):
    cols, rows = size()
    out = ["\x1b[H\x1b[2J"]
    for row, item in enumerate(rows_layout(), 1):
        if row > rows:
            break
        if item is None:
            continue
        kind, what = item
        if kind == "header":
            title = next(t for n, t, _b in SECTIONS if n == what)
            count = len(next(b for n, _t, b in SECTIONS if n == what))
            text = (f"  ▸ {title}  ({count} hidden, click to show)" if what in folded
                    else f"  ▾ {title}")
            out.append(f"\x1b[{row};1H\x1b[38;5;243m{text[:cols]}\x1b[0m")
            continue
        label, cmd, key = what
        lit = (cmd == "back" and back) or (cmd == "fix" and missing)
        if cmd == "fix" and missing:
            label = f"Bring back {missing}"
        if cmd == "back":
            label = f"◀ Back to {back}" if back else "◀ Go back"
        if cmd == "follow":
            key = "● on" if follow else "○ off"
        label_text = f"  {label}"
        pad = cols - len(label_text) - len(key) - 2
        if key and pad >= 1:
            key_text = " " * pad + key + "  "
        else:
            label_text, key_text = label_text[:cols].ljust(cols), ""
        if pressed == row:
            style, key_style = "\x1b[48;5;237;38;5;255m", "\x1b[38;5;250m"
        elif lit:
            style, key_style = "\x1b[48;5;236;1;38;5;11m", "\x1b[22;38;5;250m"
        elif cmd == "back":
            style, key_style = "\x1b[48;5;233;38;5;242m", "\x1b[38;5;240m"
        else:
            style, key_style = "\x1b[48;5;233;38;5;252m", "\x1b[38;5;242m"
        out.append(f"\x1b[{row};1H{style}{label_text}{key_style}{key_text}\x1b[0m")
    sys.stdout.write("".join(out))
    sys.stdout.flush()


def click(row):
    layout = rows_layout()
    if not 1 <= row <= len(layout) or layout[row - 1] is None:
        return
    kind, what = layout[row - 1]
    if kind == "header":
        folded.symmetric_difference_update({what})
        save_folded()
        draw()
        fit()
        return
    draw(pressed=row)
    subprocess.Popen(
        [IDE, what[1]],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    time.sleep(0.15)
    draw()


def parse_clicks(data):
    """Yield rows of left-button presses from SGR mouse reports."""
    text = data.decode("latin-1")
    pos = 0
    while True:
        start = text.find("\x1b[<", pos)
        if start < 0:
            return
        end = start + 3
        while end < len(text) and text[end] not in "Mm":
            end += 1
        if end >= len(text):
            return
        parts = text[start + 3 : end].split(";")
        pos = end + 1
        if text[end] == "M" and len(parts) == 3 and parts[0] == "0":
            try:
                yield int(parts[2])
            except ValueError:
                pass


def main():
    global resized, window, back, follow, session, me, folded, missing
    session, window, me = find_self()
    folded = load_folded()
    fit()
    fd = sys.stdin.fileno()
    saved = termios.tcgetattr(fd)
    signal.signal(signal.SIGWINCH, on_resize)
    sys.stdout.write("\x1b[?25l\x1b[?1000h\x1b[?1006h")
    try:
        tty.setraw(fd)
        while True:
            if resized:
                resized = False
                draw()
                if not fitted:
                    fit()
            try:
                ready, _, _ = select.select([fd], [], [], 0.5)
            except InterruptedError:
                continue
            now = (read_back(), read_follow(), read_missing())
            if now != (back, follow, missing):
                back, follow, missing = now
                draw()
            if not ready:
                continue
            data = os.read(fd, 1024)
            if not data:
                return
            for row in parse_clicks(data):
                click(row)
    finally:
        termios.tcsetattr(fd, termios.TCSADRAIN, saved)
        sys.stdout.write("\x1b[?1000l\x1b[?1006l\x1b[?25h\x1b[0m\x1b[2J\x1b[H")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
