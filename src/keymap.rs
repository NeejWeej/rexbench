//! Isolated terminal / Rex Mac App key-translation & compatibility layer.
//!
//! All macOS / Rex terminal input quirks live in this single module so that if
//! Rex changes how it forwards keys or mouse modifiers in a future release,
//! every compatibility mapping can be inspected, adjusted, or toggled in one
//! place without hunting through `editor.rs`, `theme.rs`, or `term.rs`.
//!
//! ## Known Rex Mac App / macOS Terminal Translations (verified on Rex 1.0+)
//!
//! 1. **`Option+←` / `Option+→` → `Alt+b` / `Alt+f`**
//!    Even under Kitty keyboard protocol, Rex Mac App translates `Option+←` into
//!    `\x1b[98;3u` (`Alt+b`) and `Option+→` into `\x1b[102;3u` (`Alt+f`) so shells
//!    get readline word movement out of the box.
//! 2. **`Cmd+←` / `Cmd+→` → `Ctrl+A` / `Ctrl+E` (and `Cmd+Backspace` → `Ctrl+U`)**
//!    Rex translates `Cmd+←` into `^A` (`Ctrl+A`) and `Cmd+→` into `^E` (`Ctrl+E`).
//!    When `readline_line_keys` is enabled (default), `Ctrl+A`/`Ctrl+E` jump to
//!    smart line start / line end (with `Shift` extending selection), `Ctrl+U`/
//!    `Ctrl+K` delete to line start/end, and **`Option+A` (`Alt+A`)** (plus `Cmd+A`
//!    when forwarded) triggers Select All.
//! 3. **`Shift+Click` mouse-reporting bypass → `Option+Click` extends selection**
//!    Rex Mac App reserves `Shift+Click` locally for native terminal text selection
//!    and never sends an SGR click while Shift is held, whereas `Option+Click` is
//!    forwarded as SGR `btn=8` (`mods.alt = true`). `extend_selection_click()`
//!    therefore accepts either `Shift+Click` (for terminals that forward it) or
//!    `Option+Click`, leaving `Cmd+Click` (via Kitty `>31u` modifier tracking),
//!    `Ctrl+Click`, `F12`, and Right-Click for Go-to-Definition.

use crate::term::{Key, Modifiers};

/// High-level editor / input navigation & editing actions resolved from raw
/// terminal key events (absorbing macOS / Rex terminal translations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatAction {
    /// Jump one word left (`Option+←`, `Ctrl+←`, or Rex `Alt+b`).
    WordLeft { select: bool },
    /// Jump one word right (`Option+→`, `Ctrl+→`, or Rex `Alt+f`).
    WordRight { select: bool },
    /// Delete one word forward (`Option+Delete`, `Ctrl+Delete`, or `Alt+d`).
    DeleteWordRight,
    /// Jump to smart line start (`Cmd+←`, `Home`, or Rex `Ctrl+A`).
    LineStart { select: bool },
    /// Jump to line end (`Cmd+→`, `End`, or Rex `Ctrl+E`).
    LineEnd { select: bool },
    /// Delete from cursor to start of line (`Cmd+Backspace` or Rex `Ctrl+U`).
    DeleteToLineStart,
    /// Delete from cursor to end of line (`Cmd+Delete` or `Ctrl+K`).
    DeleteToLineEnd,
    /// Select entire document / input (`Cmd+A`, `Alt+A`, or `Ctrl+A` when `readline_line_keys == false`).
    SelectAll,
}

/// Resolve macOS / Rex terminal translation shims for character keys in the editor.
///
/// `readline_line_keys`:
/// - `true` (default): `Ctrl+A` / `Ctrl+E` map to smart line start / line end
///   (matching Rex Mac App's `Cmd+←` / `Cmd+→` translation), `Ctrl+U` / `Ctrl+K`
///   delete to line start / end (`Cmd+Backspace`), and `Alt+A` / `Cmd+A` Select All.
/// - `false` (classic Linux/Windows Ctrl bindings): `Ctrl+A` is Select All.
pub fn resolve_editor_compat(
    key: &Key,
    mods: Modifiers,
    readline_line_keys: bool,
) -> Option<CompatAction> {
    match key {
        // Select All: Cmd+A always, Alt+A (Option+A) always, Ctrl+A only when readline mode is OFF
        Key::Char('a' | 'A') if mods.cmd && !mods.ctrl && !mods.alt => {
            Some(CompatAction::SelectAll)
        }
        Key::Char('a' | 'A') if mods.alt && !mods.ctrl && !mods.cmd => {
            Some(CompatAction::SelectAll)
        }
        Key::Char('a' | 'A') if mods.ctrl && !mods.alt && !mods.cmd => {
            if readline_line_keys {
                let select = mods.shift || matches!(key, Key::Char('A'));
                Some(CompatAction::LineStart { select })
            } else {
                Some(CompatAction::SelectAll)
            }
        }
        // Rex Mac App `Cmd+→` -> `Ctrl+E`
        Key::Char('e' | 'E') if readline_line_keys && mods.ctrl && !mods.alt && !mods.cmd => {
            let select = mods.shift || matches!(key, Key::Char('E'));
            Some(CompatAction::LineEnd { select })
        }
        // Rex Mac App `Cmd+Backspace` -> `Ctrl+U`
        Key::Char('u' | 'U') if readline_line_keys && mods.ctrl && !mods.alt && !mods.cmd => {
            Some(CompatAction::DeleteToLineStart)
        }
        // Readline / macOS `Ctrl+K` (unshifted) -> delete to end of line
        // (Cmd/Ctrl+Shift+K stays Delete Line in editor.rs)
        Key::Char('k') if readline_line_keys && mods.ctrl && !mods.shift && !mods.alt && !mods.cmd => {
            Some(CompatAction::DeleteToLineEnd)
        }
        // Rex Mac App `Option+←` -> `Alt+b` (`\x1b[98;3u` / `\x1bb`)
        Key::Char('b' | 'B') if mods.alt && !mods.ctrl && !mods.cmd => {
            let select = mods.shift || matches!(key, Key::Char('B'));
            Some(CompatAction::WordLeft { select })
        }
        // Rex Mac App `Option+→` -> `Alt+f` (`\x1b[102;3u` / `\x1bf`)
        Key::Char('f' | 'F') if mods.alt && !mods.ctrl && !mods.cmd => {
            let select = mods.shift || matches!(key, Key::Char('F'));
            Some(CompatAction::WordRight { select })
        }
        // macOS / readline `Alt+d` -> delete word forward
        Key::Char('d' | 'D') if mods.alt && !mods.ctrl && !mods.cmd => {
            Some(CompatAction::DeleteWordRight)
        }
        _ => None,
    }
}

/// Whether a left-click with `mods` should extend the active selection rather
/// than moving the caret or invoking Go-to-Definition.
///
/// Accepts `Shift+Click` (standard) OR `Option+Click` (works around Rex Mac App's
/// local `Shift+Click` terminal mouse-bypass).
pub fn is_extend_selection_click(mods: Modifiers) -> bool {
    mods.shift || (mods.alt && !mods.ctrl && !mods.cmd)
}

/// Whether a left-click with `mods` should invoke Go-to-Definition.
pub fn is_goto_def_click(mods: Modifiers) -> bool {
    mods.ctrl || mods.cmd
}

/// Structured reference sections rendered in the `⚙ Settings → ⌨ Keyboard & Rex Notes` tab.
pub const KEYBOARD_REFERENCE_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "EDITING & NAVIGATION",
        &[
            ("Option+← / →  (Ctrl+←/→)", "Jump word left / right (+ Shift to select); works in Find/Replace"),
            ("Cmd+← / →  (Ctrl+A / Ctrl+E)", "Smart line start / line end (+ Shift to select)"),
            ("Cmd+↑ / ↓  (Ctrl+Home/End)", "Jump to top / bottom of file (+ Shift to select)"),
            ("Option+Backspace / Delete", "Delete word left / right (also Alt+D)"),
            ("Cmd+Backspace  (Ctrl+U / Ctrl+K)", "Delete to start of line / delete to end of line"),
            ("Option+A  (or Cmd+A)", "Select all text in editor or Find/Replace input"),
            ("Option+Click  (or Shift+Click)", "Extend selection from cursor to clicked spot (incl. gutter)"),
            ("Option+↑ / ↓", "Move current line or selected lines up / down"),
            ("Option+Shift+↑ / ↓", "Duplicate current line or selected lines up / down"),
            ("Cmd+/  (Ctrl+/)", "Toggle comment (auto-inserts on blank lines; wraps HTML/CSS)"),
            ("Cmd+Enter / Shift+Cmd+Enter", "Insert blank line below / above without splitting line"),
            ("Cmd+Shift+K  (Ctrl+Shift+K)", "Delete current line or selected lines"),
            ("Cmd+S / Cmd+Z / Shift+Cmd+Z", "Save immediately / Undo / Redo (also Ctrl+Z / Ctrl+Y)"),
            ("Ctrl+F / Option+Cmd+F / Ctrl+H", "Inline Find / Find & Replace (match count, Aa, Replace All)"),
            ("Tab / Shift+Tab", "Indent / unindent selection while preserving selection"),
            ("Cmd+Click / F12 / Right-Click", "Go to definition (Option+Cmd+Click / Option+F12 opens to side)"),
            ("Cmd / Option / Right-Click link", "Open Markdown link to the side (reuses sibling pane or splits)"),
            ("Alt+Z / Alt+K / Alt+[ / Alt+]", "Word wrap / LSP hover docs / prev & next Git hunk"),
        ],
    ),
    (
        "WORKBENCH & TABS",
        &[
            ("Cmd+Shift+E", "Collapse or expand the left file tree sidebar in any tab"),
            ("Cmd+Shift+B", "Wrap/unwrap this tab side-by-side (or exit in-place mode)"),
            ("Cmd+Shift+J", "Float or minimize your wrapped terminal / coding agent drawer"),
            ("Cmd+Shift+O / Ctrl+P", "Quick Open files (file.rs:42, ~/path), @symbols, > commands"),
            ("Cmd+Shift+F / Cmd+Shift+G", "Project Search (rg + filters) / Built-in Git diff & commit"),
            ("Ctrl+T / Ctrl+W / Ctrl+Shift+T", "New embedded terminal tab / Close tab / Reopen closed tab"),
            ("Click ◫ ▾  (or Right-Click tab)", "Unified Split menu: Duplicate →/↓, Move →, or New Split"),
            ("Ctrl+Cmd+← / →", "Resize left sidebar narrower / wider"),
            ("Click ⚙ / > Settings", "Open this Settings & Keyboard Reference tab"),
        ],
    ),
    (
        "WHY SOME KEYS DIFFER IN REX (TERMINAL QUIRKS)",
        &[
            (
                "Option+←/→ → Alt+b / Alt+f",
                "Rex sends Alt+b/Alt+f for Option+Arrows; normalized in src/keymap.rs",
            ),
            (
                "Cmd+←/→ → Ctrl+A / Ctrl+E",
                "Rex sends Ctrl+A/E (and Ctrl+U for Cmd+Backspace); Option+A selects all",
            ),
            (
                "Shift+Click → Option+Click",
                "Rex reserves Shift+Click for native terminal copy; Option+Click extends selection",
            ),
            (
                "Cmd+Click via Kitty >31u",
                "Editor tracks standalone Cmd press/release so Cmd+Click jumps to definition",
            ),
            (
                "Protected native Rex keys",
                "Cmd+W, Cmd+D, Cmd+F, Cmd+Shift+T, Cmd+H, Cmd+, & Option+Z are never shadowed",
            ),
            (
                "Easy to update later",
                "All Rex translation shims live in src/keymap.rs (toggleable via Preferences)",
            ),
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rex_compat_keymap_mappings() {
        let ctrl = Modifiers { ctrl: true, ..Default::default() };
        let ctrl_shift = Modifiers { ctrl: true, shift: true, ..Default::default() };
        let alt = Modifiers { alt: true, ..Default::default() };
        let alt_shift = Modifiers { alt: true, shift: true, ..Default::default() };
        let cmd = Modifiers { cmd: true, ..Default::default() };

        // Readline / Rex macOS mode ON (default)
        assert_eq!(
            resolve_editor_compat(&Key::Char('a'), ctrl, true),
            Some(CompatAction::LineStart { select: false })
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('a'), ctrl_shift, true),
            Some(CompatAction::LineStart { select: true })
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('e'), ctrl, true),
            Some(CompatAction::LineEnd { select: false })
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('u'), ctrl, true),
            Some(CompatAction::DeleteToLineStart)
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('k'), ctrl, true),
            Some(CompatAction::DeleteToLineEnd)
        );
        // Ctrl+Shift+K is reserved for Delete Line (not handled as DeleteToLineEnd)
        assert_eq!(resolve_editor_compat(&Key::Char('k'), ctrl_shift, true), None);

        // Select All via Option+A (Alt+A) and Cmd+A
        assert_eq!(
            resolve_editor_compat(&Key::Char('a'), alt, true),
            Some(CompatAction::SelectAll)
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('a'), cmd, true),
            Some(CompatAction::SelectAll)
        );

        // Readline / Rex macOS mode OFF -> Ctrl+A returns to Select All
        assert_eq!(
            resolve_editor_compat(&Key::Char('a'), ctrl, false),
            Some(CompatAction::SelectAll)
        );
        assert_eq!(resolve_editor_compat(&Key::Char('e'), ctrl, false), None);

        // Option+Arrow Rex shims (Alt+b / Alt+f / Alt+d)
        assert_eq!(
            resolve_editor_compat(&Key::Char('b'), alt, true),
            Some(CompatAction::WordLeft { select: false })
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('b'), alt_shift, true),
            Some(CompatAction::WordLeft { select: true })
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('f'), alt, true),
            Some(CompatAction::WordRight { select: false })
        );
        assert_eq!(
            resolve_editor_compat(&Key::Char('d'), alt, true),
            Some(CompatAction::DeleteWordRight)
        );

        // Mouse helpers
        assert!(is_extend_selection_click(alt));
        assert!(is_extend_selection_click(Modifiers { shift: true, ..Default::default() }));
        assert!(!is_extend_selection_click(cmd));
        assert!(is_goto_def_click(cmd));
        assert!(is_goto_def_click(ctrl));
        assert!(!is_goto_def_click(alt));
    }
}
