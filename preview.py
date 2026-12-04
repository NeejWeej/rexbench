#!/usr/bin/env python3
"""Markdown preview pane for the `ide` workbench: glow's viewer, restarted
whenever the pane changes size.

glow's viewer (glow -t) reloads when the file changes, but in Rex it went blank
after the pane was resized right after it started, so start it afresh at
the new size instead. Quitting glow (q) closes the pane.

Usage: preview.py FILE
"""

import os
import signal
import subprocess
import sys
import time

resized = False


def on_resize(_signum, _frame):
    global resized
    resized = True


def main():
    global resized
    signal.signal(signal.SIGWINCH, on_resize)
    while True:
        resized = False
        child = subprocess.Popen(["glow", "-t", "-s", "dark", sys.argv[1]])
        while child.poll() is None:
            if resized:
                # Let the size settle, then start over at the new size.
                time.sleep(0.3)
                child.terminate()
                try:
                    child.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
                sys.stdout.write("\x1b[?1049l\x1b[2J\x1b[H")
                sys.stdout.flush()
                break
            time.sleep(0.1)
        else:
            return  # glow ended by itself: the person pressed q


if __name__ == "__main__":
    main()
