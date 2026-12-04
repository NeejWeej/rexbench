#!/usr/bin/env python3
"""Background helper for one `ide` workbench tab.

Usage: guard.py SESSION_ID WINDOW_ID

Follows the session's layout through `rex events` and:
- remembers the editor pane focused last, so `ide open` targets it;
- replaces a plain shell pane split off an editor (with Rex's own split)
  with an editor, like splitting an editor in VS Code;
- puts the buttons, file tree or editor back if one of them is closed;
- if "Undo Close" brings back a buttons pane or file tree that was already
  replaced, closes the extra copy;
- stops IDE programs whose pane has been closed for a minute (the Rex app
  keeps closed panes running for a while so they can be undone).

Exits when the tab is gone or no longer holds workbench panes.
"""

import json
import os
import select
import subprocess
import sys
import time

IDE = os.environ["IDE_BIN"]
STATE = os.environ["IDE_STATE"]
REQUIRED = ("ide-buttons", "ide-tree", "ide-editor")
SINGLE = ("ide-buttons", "ide-tree")
PANE_PROGRAMS = (b"_buttons", b"_tree", b"_editor")
ORPHAN_GRACE = 60.0


def rex_json(*args):
    try:
        out = subprocess.run(
            ["rex", *args], capture_output=True, text=True, timeout=10
        ).stdout
        return json.loads(out)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None


def spawn(args, rex_block):
    env = dict(os.environ, REX_BLOCK=rex_block)
    subprocess.Popen(
        [IDE, *args],
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )


def leaves_with_siblings(node, sibling=None):
    """Yield (block_id, sibling_block_id_or_None) for each leaf of a layout."""
    if "block_id" in node:
        yield node["block_id"], sibling
        return
    split = node.get("split") or {}
    before, after = split.get("before"), split.get("after")
    if before:
        yield from leaves_with_siblings(before, after.get("block_id") if after else None)
    if after:
        yield from leaves_with_siblings(after, before.get("block_id") if before else None)


class Guard:
    def __init__(self, session, window):
        self.session = session
        self.window = window
        self.seen = None
        self.heal_after = 0.0  # when to repair missing panes, 0 = nothing due
        self.last_heal = 0.0
        self.orphans = {}  # pid -> first time seen without a pane
        self.last_sweep = 0.0

    def check(self):
        """Look at the tab once. Returns False when the guard should exit."""
        view = rex_json("api", "call", "session.view",
                        json.dumps({"session_id": self.session}))
        if view is None:
            # Stop if the session is gone; otherwise it was a server hiccup.
            sessions = rex_json("ls", "--json")
            if isinstance(sessions, dict):
                ids = {x.get("session_id") for x in sessions.get("sessions", [])}
                if self.session not in ids:
                    return False
            return True
        win = next((w for w in view.get("windows", [])
                    if w.get("window_id") == self.window), None)
        if win is None:
            return False
        tiled = next((l for l in win.get("layers", []) if l.get("kind") == "tiled"), None)
        labels = {}
        for layer in win.get("layers", []):
            for block in layer.get("blocks", []):
                labels[block["block_id"]] = block.get("label", "")
        if not any(l.startswith("ide-") for l in labels.values()):
            return False

        focused = win.get("focused_block_id")
        if labels.get(focused) == "ide-editor":
            os.makedirs(os.path.join(STATE, "focus"), exist_ok=True)
            path = os.path.join(STATE, "focus", self.window.split(":")[-1])
            with open(path, "w") as f:
                f.write(focused + "\n")

        pairs = list(leaves_with_siblings(tiled["layout"])) if tiled else []
        if self.seen is None:
            self.seen = {block for block, _ in pairs}
        for block, sibling in pairs:
            if block in self.seen:
                continue
            self.seen.add(block)
            if labels.get(block) == "shell" and labels.get(sibling) == "ide-editor":
                spawn(["_adopt", block], block)

        # Undo Close can bring back a pane that was already replaced.
        for single in SINGLE:
            copies = sorted(b for b, l in labels.items() if l == single)
            for extra in copies[1:]:
                subprocess.run(["rex", "block", "close", extra],
                               capture_output=True, timeout=10)

        present = set(labels.values())
        # Tell the buttons pane what was closed and doesn't come back by itself.
        missing = "" if "ide-term" in present else "terminal"
        os.makedirs(os.path.join(STATE, "missing"), exist_ok=True)
        with open(os.path.join(STATE, "missing", self.window.split(":")[-1]), "w") as f:
            f.write(missing + "\n")
        if any(r not in present for r in REQUIRED):
            # Wait a moment: panes being created or replaced show up shortly.
            if not self.heal_after:
                self.heal_after = time.time() + 1.0
        else:
            self.heal_after = 0.0
        self.anchor = next(iter(labels), None)
        return True

    def sweep(self):
        """Stop IDE pane programs whose Rex pane no longer exists (Linux)."""
        now = time.time()
        if now - self.last_sweep < 10 or not os.path.isdir("/proc/self"):
            return
        self.last_sweep = now
        listing = rex_json("api", "call", "session.list_blocks",
                           json.dumps({"session_id": self.session}))
        if listing is None:
            return
        live = {b["block_id"] for b in listing.get("blocks", [])
                if b.get("placement") == "placed"}
        ide = IDE.encode()
        found = set()
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            try:
                with open(f"/proc/{entry}/cmdline", "rb") as f:
                    argv = f.read().split(b"\0")
                if len(argv) < 3 or argv[1] != ide or argv[2] not in PANE_PROGRAMS:
                    continue
                with open(f"/proc/{entry}/environ", "rb") as f:
                    env = dict(kv.split(b"=", 1) for kv in f.read().split(b"\0") if b"=" in kv)
            except OSError:
                continue
            block = env.get(b"REX_BLOCK", b"").decode()
            if not block or block in live or not self.in_session(block, listing):
                continue
            pid = int(entry)
            found.add(pid)
            first = self.orphans.setdefault(pid, now)
            if now - first >= ORPHAN_GRACE:
                try:
                    os.killpg(os.getpgid(pid), 15)
                except OSError:
                    pass
        self.orphans = {p: t for p, t in self.orphans.items() if p in found}

    def in_session(self, block, listing):
        """A block this session knew about: listed, or remembered from earlier views."""
        listed = {b["block_id"] for b in listing.get("blocks", [])}
        return block in listed or block in (self.seen or set())

    def maybe_heal(self):
        now = time.time()
        if not self.heal_after or now < self.heal_after or now - self.last_heal < 3:
            return
        self.heal_after = 0.0
        if not self.check() or not self.heal_after:
            return
        self.heal_after = 0.0
        self.last_heal = now
        if self.anchor:
            spawn(["_heal"], self.anchor)


def main():
    session, window = sys.argv[1], sys.argv[2]
    guard = Guard(session, window)
    if not guard.check():
        return
    while True:
        proc = subprocess.Popen(
            ["rex", "events", "-s", session, "--json"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        fd = proc.stdout.fileno()
        os.set_blocking(fd, False)
        buf = b""
        try:
            while True:
                ready, _, _ = select.select([fd], [], [], 0.5)
                guard.maybe_heal()
                guard.sweep()
                if not ready:
                    continue
                try:
                    chunk = os.read(fd, 65536)
                except BlockingIOError:
                    continue
                if not chunk:
                    break
                buf += chunk
                changed = False
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    if b"session_view_changed" in line:
                        changed = True
                if changed and not guard.check():
                    return
        finally:
            proc.terminate()
        # The event stream ended (server restart?). Stop if the tab is gone.
        time.sleep(2)
        if not guard.check():
            return


if __name__ == "__main__":
    main()
