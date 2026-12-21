//! Raw terminal management, SGR mouse (click/drag/hover/wheel), Kitty keyboard
//! protocol + legacy escape sequence parser, OSC 10/11 + 997 live theme detection,
//! and OSC 52 + system clipboard integration.

use std::io::{self, Write};
use std::os::unix::io::RawFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::theme::Rgb;

static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    RESIZED.store(true, Ordering::SeqCst);
}

pub fn take_resized() -> bool {
    RESIZED.swap(false, Ordering::SeqCst)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
    pub px_w: usize,
    pub px_h: usize,
}

impl TermSize {
    pub fn query(fd: RawFd) -> Self {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            Self {
                cols: ws.ws_col as usize,
                rows: ws.ws_row as usize,
                px_w: ws.ws_xpixel as usize,
                px_h: ws.ws_ypixel as usize,
            }
        } else {
            Self {
                cols: 80,
                rows: 24,
                px_w: 640,
                px_h: 384,
            }
        }
    }

    pub fn cell_px(&self) -> (f32, f32) {
        let cw = if self.px_w > 0 && self.cols > 0 {
            (self.px_w as f32 / self.cols as f32).clamp(4.0, 40.0)
        } else {
            8.0
        };
        let ch = if self.px_h > 0 && self.rows > 0 {
            (self.px_h as f32 / self.rows as f32).clamp(8.0, 80.0)
        } else {
            16.0
        };
        (cw, ch)
    }
}

/// RAII guard for raw terminal mode + alt screen + mouse + Kitty keyboard + theme notifications.
pub struct RawTerminal {
    fd: RawFd,
    saved: libc::termios,
    kitty_kbd: bool,
    mouse_motion: bool,
    focus_events: bool,
}

impl RawTerminal {
    pub fn enter(kitty_kbd: bool, mouse_motion: bool) -> io::Result<Self> {
        Self::enter_inner(if kitty_kbd { 1 } else { 0 }, mouse_motion, false)
    }

    /// Enter raw terminal mode for `rb-editor` with full Kitty keyboard progressive enhancement
    /// (`>31u`: disambiguate + press/release + alternate keys + standalone modifiers + text)
    /// and FocusIn/FocusOut reporting (`?1004h`) so held `Shift`/`Cmd` modifiers work reliably
    /// with mouse clicks (e.g. `Shift+Click` selection & `Cmd+Click` Go-to-Definition) even
    /// when a terminal omits the Shift/Cmd bits from SGR mouse events.
    pub fn enter_editor(mouse_motion: bool) -> io::Result<Self> {
        Self::enter_inner(31, mouse_motion, true)
    }

    fn enter_inner(kitty_flags: u8, mouse_motion: bool, focus_events: bool) -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }

        // Set SIGWINCH handler
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_sigwinch as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
        }

        let mut seq = String::new();
        // Alt screen, hide cursor, bracketed paste, SGR mouse
        seq.push_str("\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[?1000h\x1b[?1002h");
        if mouse_motion {
            seq.push_str("\x1b[?1003h");
        }
        seq.push_str("\x1b[?1006h");
        if focus_events {
            seq.push_str("\x1b[?1004h");
        }
        // Enable Kitty keyboard protocol
        if kitty_flags > 0 {
            seq.push_str(&format!("\x1b[>{kitty_flags}u"));
        }
        // Subscribe to light/dark color scheme updates (mode 2031) & query OSC 10/11
        seq.push_str("\x1b[?2031h\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[?996n");

        let mut out = io::stdout();
        out.write_all(seq.as_bytes())?;
        out.flush()?;

        Ok(Self {
            fd,
            saved,
            kitty_kbd: kitty_flags > 0,
            mouse_motion,
            focus_events,
        })
    }

    pub fn write_all(&self, data: &str) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        // Single coalesced syscall wrapped in synchronized update (CSI ?2026h/l)
        let mut packet = Vec::with_capacity(data.len() + 16);
        packet.extend_from_slice(b"\x1b[?2026h");
        packet.extend_from_slice(data.as_bytes());
        packet.extend_from_slice(b"\x1b[?2026l");
        let mut out = io::stdout().lock();
        out.write_all(&packet)?;
        out.flush()
    }

    pub fn query_theme(&self) {
        let _ = io::stdout().write_all(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
        let _ = io::stdout().flush();
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let mut seq = String::new();
        if self.kitty_kbd {
            seq.push_str("\x1b[<u");
        }
        if self.mouse_motion {
            seq.push_str("\x1b[?1003l");
        }
        if self.focus_events {
            seq.push_str("\x1b[?1004l");
        }
        // Clear any kitty graphics, disable mouse/paste/scheme, restore cursor & screen
        seq.push_str("\x1b_Ga=d,d=a,q=2\x1b\\");
        seq.push_str("\x1b[?2031l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?25h\x1b[0m\x1b[?1049l");
        let _ = io::stdout().write_all(seq.as_bytes());
        let _ = io::stdout().flush();
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.saved);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub cmd: bool,
}

impl Modifiers {
    pub fn from_kitty(bits: u32) -> Self {
        let m = bits.saturating_sub(1);
        Self {
            shift: (m & 1) != 0,
            alt: (m & 2) != 0,
            ctrl: (m & 4) != 0,
            cmd: (m & 8) != 0,
        }
    }

    pub fn none(&self) -> bool {
        !self.shift && !self.alt && !self.ctrl && !self.cmd
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Down(MouseBtn),
    Up(MouseBtn),
    Drag(MouseBtn),
    Move,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseBtn {
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModKey {
    LeftShift,
    RightShift,
    LeftCtrl,
    RightCtrl,
    LeftAlt,
    RightAlt,
    LeftCmd,
    RightCmd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Key(Key, Modifiers),
    ModifierKey {
        key: ModKey,
        pressed: bool,
    },
    Focus(bool),
    Mouse {
        kind: MouseKind,
        col: usize, // 0-based
        row: usize, // 0-based
        mods: Modifiers,
    },
    Paste(String),
    ThemeColor {
        is_bg: bool,
        rgb: Rgb,
    },
    ColorScheme {
        light: bool,
    },
}

/// Parse an OSC 10/11 RGB color reply (`rgb:rrrr/gggg/bbbb`).
pub fn parse_osc_rgb(val: &str) -> Option<Rgb> {
    let body = val.strip_prefix("rgb:").or_else(|| val.strip_prefix("rgba:"))?;
    let mut parts = body.split('/');
    let parse_ch = |s: &str| -> Option<u8> {
        if s.is_empty() || s.len() > 4 {
            return None;
        }
        let v = u32::from_str_radix(s, 16).ok()?;
        let max = (1u32 << (s.len() * 4)) - 1;
        Some(((v as f32 / max as f32) * 255.0).round() as u8)
    };
    Some(Rgb(
        parse_ch(parts.next()?)?,
        parse_ch(parts.next()?)?,
        parse_ch(parts.next()?)?,
    ))
}

/// Incremental escape-sequence & input parser. Returns parsed events and keeps
/// any incomplete trailing bytes in `buf` (never wedging on malformed sequences).
pub fn parse_events(buf: &mut Vec<u8>) -> Vec<Event> {
    parse_events_opts(buf, false)
}

/// Same as `parse_events`, with `kitty_kbd = true` telling the parser that real
/// Esc keypresses arrive as `\x1b[27u`, so a lone trailing `\x1b` is kept as
/// the start of a split escape sequence instead of being flushed as `Key::Esc`.
pub fn parse_events_opts(buf: &mut Vec<u8>, kitty_kbd: bool) -> Vec<Event> {
    let mut events = Vec::new();
    let mut i = 0;

    while i < buf.len() {
        let b = buf[i];

        if b == 0x1b {
            // Trailing ESC at end of chunk: if it follows other parsed events OR Kitty
            // keyboard mode is active, keep it in `buf` so a split CSI/OSC sequence never tears!
            if i + 1 >= buf.len() {
                if i > 0 || kitty_kbd {
                    break;
                }
                events.push(Event::Key(Key::Esc, Modifiers::default()));
                i += 1;
                break;
            }
            let next = buf[i + 1];

            // OSC: ESC ] ... (BEL or ESC \)
            if next == b']' {
                let mut end = None;
                let mut term_len = 1;
                let mut j = i + 2;
                while j < buf.len() {
                    if buf[j] == 0x07 {
                        end = Some(j);
                        term_len = 1;
                        break;
                    }
                    if buf[j] == 0x1b && j + 1 < buf.len() && buf[j + 1] == b'\\' {
                        end = Some(j);
                        term_len = 2;
                        break;
                    }
                    j += 1;
                }
                if let Some(e) = end {
                    if let Ok(text) = std::str::from_utf8(&buf[i + 2..e]) {
                        if let Some((code, val)) = text.split_once(';') {
                            if (code == "10" || code == "11")
                                && let Some(rgb) = parse_osc_rgb(val)
                            {
                                events.push(Event::ThemeColor {
                                    is_bg: code == "11",
                                    rgb,
                                });
                            }
                        }
                    }
                    i = e + term_len;
                    continue;
                } else if buf.len() - i > 4096 {
                    // Never wedge permanently on an unterminated OSC
                    i += 2;
                    continue;
                } else {
                    break;
                }
            }

            // APC / DCS / PM / SOS: ESC (_ | P | ^ | X) ... ESC \
            if matches!(next, b'_' | b'P' | b'^' | b'X') {
                let mut end = None;
                let mut j = i + 2;
                while j + 1 < buf.len() {
                    if buf[j] == 0x1b && buf[j + 1] == b'\\' {
                        end = Some(j + 2);
                        break;
                    }
                    j += 1;
                }
                if let Some(e) = end {
                    i = e;
                    continue;
                } else if buf.len() - i > 4096 {
                    i += 2;
                    continue;
                } else {
                    break;
                }
            }

            // SS3: ESC O <ch> (F1-F4, arrows/home/end on some terms)
            if next == b'O' {
                if i + 2 >= buf.len() {
                    break;
                }
                let ev = match buf[i + 2] {
                    b'P' => Some(Key::F(1)),
                    b'Q' => Some(Key::F(2)),
                    b'R' => Some(Key::F(3)),
                    b'S' => Some(Key::F(4)),
                    b'A' => Some(Key::Up),
                    b'B' => Some(Key::Down),
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    _ => None,
                };
                if let Some(k) = ev {
                    events.push(Event::Key(k, Modifiers::default()));
                }
                i += 3;
                continue;
            }

            // CSI: ESC [ ...
            if next == b'[' {
                // Check bracketed paste start: ESC [ 200 ~
                if buf[i..].starts_with(b"\x1b[200~") {
                    if let Some(pos) = find_subslice(&buf[i + 6..], b"\x1b[201~") {
                        let raw = &buf[i + 6..i + 6 + pos];
                        let s = String::from_utf8_lossy(raw).replace("\r\n", "\n").replace('\r', "\n");
                        events.push(Event::Paste(s));
                        i = i + 6 + pos + 6;
                        continue;
                    } else {
                        break; // wait for paste end
                    }
                }

                // Find CSI final byte (0x40..=0x7E)
                let mut j = i + 2;
                while j < buf.len() && !(0x40..=0x7e).contains(&buf[j]) {
                    j += 1;
                }
                if j >= buf.len() {
                    if buf.len() - i > 64 {
                        // Never wedge on a corrupted CSI
                        i += 2;
                        continue;
                    }
                    break; // incomplete CSI
                }
                let final_byte = buf[j];
                let params = std::str::from_utf8(&buf[i + 2..j]).unwrap_or("");
                if let Some(ev) = parse_csi(params, final_byte) {
                    events.push(ev);
                }
                i = j + 1;
                continue;
            }

            // Alt + char: ESC <printable> or ESC <DEL>
            if next == 0x7f || next == 0x08 {
                events.push(Event::Key(
                    Key::Backspace,
                    Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                ));
                i += 2;
                continue;
            }
            if (0x20..0x7f).contains(&next) {
                let ch = next as char;
                events.push(Event::Key(
                    Key::Char(ch),
                    Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                ));
                i += 2;
                continue;
            }

            // Fallback: consume ESC
            events.push(Event::Key(Key::Esc, Modifiers::default()));
            i += 1;
            continue;
        }

        // Control keys (legacy)
        match b {
            b'\r' | b'\n' => {
                events.push(Event::Key(Key::Enter, Modifiers::default()));
                i += 1;
            }
            b'\t' => {
                events.push(Event::Key(Key::Tab, Modifiers::default()));
                i += 1;
            }
            0x7f | 0x08 => {
                events.push(Event::Key(Key::Backspace, Modifiers::default()));
                i += 1;
            }
            1..=26 => {
                let ch = (b + b'a' - 1) as char;
                events.push(Event::Key(
                    Key::Char(ch),
                    Modifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                ));
                i += 1;
            }
            0x00 => {
                events.push(Event::Key(
                    Key::Char(' '),
                    Modifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                ));
                i += 1;
            }
            0x1f => {
                events.push(Event::Key(
                    Key::Char('/'),
                    Modifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                ));
                i += 1;
            }
            _ => {
                // UTF-8 character
                let rest = &buf[i..];
                match std::str::from_utf8(rest) {
                    Ok(s) => {
                        if let Some(ch) = s.chars().next() {
                            if !ch.is_control() {
                                events.push(Event::Key(Key::Char(ch), Modifiers::default()));
                            }
                            i += ch.len_utf8();
                        } else {
                            i += 1;
                        }
                    }
                    Err(e) => {
                        let valid = e.valid_up_to();
                        if valid > 0 {
                            let s = &rest[..valid];
                            if let Some(ch) = std::str::from_utf8(s).ok().and_then(|s| s.chars().next()) {
                                if !ch.is_control() {
                                    events.push(Event::Key(Key::Char(ch), Modifiers::default()));
                                }
                                i += ch.len_utf8();
                            } else {
                                i += 1;
                            }
                        } else if e.error_len().is_none() {
                            // Incomplete trailing UTF-8 byte sequence
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
            }
        }
    }

    if i > 0 {
        buf.drain(..i);
    }
    events
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_csi(params: &str, final_byte: u8) -> Option<Event> {
    // SGR mouse: ESC [ < btn ; col ; row M|m
    if let Some(rest) = params.strip_prefix('<') {
        if final_byte == b'M' || final_byte == b'm' {
            let mut parts = rest.split(';');
            let btn: u32 = parts.next()?.parse().ok()?;
            let col: usize = parts.next()?.parse::<usize>().ok()?.saturating_sub(1);
            let row: usize = parts.next()?.parse::<usize>().ok()?.saturating_sub(1);
            let press = final_byte == b'M';
            let mods = Modifiers {
                shift: (btn & 4) != 0,
                alt: (btn & 8) != 0,
                ctrl: (btn & 16) != 0,
                cmd: false,
            };
            let motion = (btn & 32) != 0;
            let wheel = (btn & 64) != 0;
            let code = btn & 3;
            let kind = if wheel {
                if !press {
                    return None;
                }
                match code {
                    0 => MouseKind::ScrollUp,
                    1 => MouseKind::ScrollDown,
                    2 => MouseKind::ScrollLeft,
                    _ => MouseKind::ScrollRight,
                }
            } else if motion {
                match code {
                    0 => MouseKind::Drag(MouseBtn::Left),
                    1 => MouseKind::Drag(MouseBtn::Middle),
                    2 => MouseKind::Drag(MouseBtn::Right),
                    _ => MouseKind::Move,
                }
            } else {
                let button = match code {
                    0 => MouseBtn::Left,
                    1 => MouseBtn::Middle,
                    _ => MouseBtn::Right,
                };
                if press {
                    MouseKind::Down(button)
                } else {
                    MouseKind::Up(button)
                }
            };
            return Some(Event::Mouse {
                kind,
                col,
                row,
                mods,
            });
        }
        return None;
    }

    // Private replies: color scheme (?997;1n dark / ?997;2n light), DA1, Kitty query
    if let Some(rest) = params.strip_prefix('?') {
        if final_byte == b'n' {
            if rest == "997;1" {
                return Some(Event::ColorScheme { light: false });
            }
            if rest == "997;2" {
                return Some(Event::ColorScheme { light: true });
            }
        }
        return None;
    }

    // FocusIn / FocusOut (CSI I / CSI O)
    if params.is_empty() && final_byte == b'I' {
        return Some(Event::Focus(true));
    }
    if params.is_empty() && final_byte == b'O' {
        return Some(Event::Focus(false));
    }

    // Kitty keyboard protocol: ESC [ codepoint [:shifted[:base]] [; mods[:event] [; text]] u
    if final_byte == b'u' {
        let mut semi = params.split(';');
        let code_part = semi.next().unwrap_or("");
        let mod_part = semi.next().unwrap_or("1");
        let text_part = semi.next();
        let is_release = mod_part
            .split_once(':')
            .is_some_and(|(_, ev_type)| ev_type == "3");
        let mut code_fields = code_part.split(':');
        let cp: u32 = code_fields.next()?.parse().ok()?;
        let shifted_cp: Option<u32> = code_fields.next().and_then(|s| s.parse().ok());

        // Standalone modifier key press / release (Kitty flags 2+8)
        let mod_key = match cp {
            57441 => Some(ModKey::LeftShift),
            57442 => Some(ModKey::LeftCtrl),
            57443 => Some(ModKey::LeftAlt),
            57444 => Some(ModKey::LeftCmd),
            57447 => Some(ModKey::RightShift),
            57448 => Some(ModKey::RightCtrl),
            57449 => Some(ModKey::RightAlt),
            57450 => Some(ModKey::RightCmd),
            _ => None,
        };
        if let Some(mk) = mod_key {
            return Some(Event::ModifierKey {
                key: mk,
                pressed: !is_release,
            });
        }
        // Ignore release events for all non-modifier keys
        if is_release {
            return None;
        }

        let mod_bits: u32 = mod_part.split(':').next().unwrap_or("1").parse().unwrap_or(1);
        let mut mods = Modifiers::from_kitty(mod_bits);

        let key = match cp {
            27 => Key::Esc,
            13 | 57414 => Key::Enter,
            9 => Key::Tab,
            127 | 8 => Key::Backspace,
            57358..=57369 => Key::F((cp - 57357) as u8),
            // Ignore remaining Kitty functional PUA keys (CapsLock, NumLock, Media, etc.)
            57344..=63743 => return None,
            _ => {
                // Tier 1: associated text field (flag 16) for plain/shifted typing on any layout
                if !mods.ctrl && !mods.alt && !mods.cmd {
                    if let Some(tp) = text_part {
                        if let Some(tc) = tp
                            .split(':')
                            .next()
                            .and_then(|s| s.parse::<u32>().ok())
                            .and_then(char::from_u32)
                            .filter(|c| !c.is_control())
                        {
                            mods.shift = false;
                            return Some(Event::Key(Key::Char(tc), mods));
                        }
                    }
                }
                // Tier 2 & 3: shifted alternate codepoint (flag 4) or US-ASCII shift fallback
                let use_cp = if mods.shift && !mods.ctrl && !mods.alt && !mods.cmd {
                    if let Some(sc) = shifted_cp {
                        mods.shift = false;
                        sc
                    } else if let Some(ch) = char::from_u32(cp) {
                        if let Some(sh) = ascii_shifted(ch) {
                            mods.shift = false;
                            sh as u32
                        } else {
                            cp
                        }
                    } else {
                        cp
                    }
                } else {
                    cp
                };
                let ch = char::from_u32(use_cp)?;
                if ch == ' ' && mods.shift && !mods.ctrl && !mods.alt && !mods.cmd {
                    mods.shift = false;
                }
                Key::Char(ch)
            }
        };
        return Some(Event::Key(key, mods));
    }

    // Standard CSI keys with optional modifier & Kitty event type (e.g. 1;2D, 1;1:3D, 5;5~)
    let mut parts = params.split(';');
    let first: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let mod_field = parts.next().unwrap_or("1");
    if mod_field
        .split_once(':')
        .is_some_and(|(_, ev_type)| ev_type == "3")
    {
        return None;
    }
    let mod_bits: u32 = mod_field
        .split(':')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let mods = Modifiers::from_kitty(mod_bits);

    let key = match final_byte {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'H' => Key::Home,
        b'F' => Key::End,
        b'Z' => {
            return Some(Event::Key(
                Key::Tab,
                Modifiers {
                    shift: true,
                    ..mods
                },
            ));
        }
        b'P' => Key::F(1),
        b'Q' => Key::F(2),
        b'R' => Key::F(3),
        b'S' => Key::F(4),
        b'~' => match first {
            1 | 7 => Key::Home,
            3 => Key::Delete,
            4 | 8 => Key::End,
            5 => Key::PageUp,
            6 => Key::PageDown,
            11 => Key::F(1),
            12 => Key::F(2),
            13 => Key::F(3),
            14 => Key::F(4),
            15 => Key::F(5),
            17 => Key::F(6),
            18 => Key::F(7),
            19 => Key::F(8),
            20 => Key::F(9),
            21 => Key::F(10),
            23 => Key::F(11),
            24 => Key::F(12),
            _ => return None,
        },
        _ => return None,
    };

    Some(Event::Key(key, mods))
}

fn ascii_shifted(c: char) -> Option<char> {
    if c.is_ascii_lowercase() {
        return Some(c.to_ascii_uppercase());
    }
    Some(match c {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        '`' => '~',
        _ => return None,
    })
}

/// Drain all immediately available bytes from STDIN without blocking after the first read.
/// Coalesces rapid trackpad scroll bursts and key repeats into a single redraw!
/// Returns `Ok(false)` on clean EOF/disconnect.
pub fn drain_stdin(buf: &mut Vec<u8>) -> io::Result<bool> {
    let fd = libc::STDIN_FILENO;
    let mut tmp = [0u8; 8192];
    let n = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut _, tmp.len()) };
    if n == 0 {
        return Ok(false);
    }
    if n < 0 {
        let err = io::Error::last_os_error();
        if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
            return Ok(true);
        }
        return Err(err);
    }
    buf.extend_from_slice(&tmp[..n as usize]);

    // Drain any additional queued bytes (e.g. momentum trackpad scroll events or split OSC replies)
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = if buf.last() == Some(&0x1b) { 15 } else { 0 };
    if unsafe { libc::poll(&mut pfd, 1, timeout) } > 0 && (pfd.revents & libc::POLLIN) != 0 {
        loop {
            let m = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut _, tmp.len()) };
            if m <= 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..m as usize]);
            if buf.len() > 65536 {
                break;
            }
            if unsafe { libc::poll(&mut pfd, 1, 0) } <= 0 || (pfd.revents & libc::POLLIN) == 0 {
                break;
            }
        }
    }
    Ok(true)
}

/// Copy text to both the remote terminal clipboard (OSC 52) and local clipboard if available.
pub fn clipboard_set(text: &str) {
    // OSC 52 works across SSH / remote Rex servers directly into the Mac app clipboard.
    let encoded = base64_encode(text.as_bytes());
    let _ = io::stdout().write_all(format!("\x1b]52;c;{encoded}\x1b\\").as_bytes());
    let _ = io::stdout().flush();

    for (cmd, args) in [
        ("pbcopy", &[][..]),
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
        ("xsel", &["--clipboard", "--input"][..]),
    ] {
        if let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            break;
        }
    }
}

pub fn clipboard_get() -> Option<String> {
    for (cmd, args) in [
        ("pbpaste", &[][..]),
        ("wl-paste", &["-n"][..]),
        ("xclip", &["-selection", "clipboard", "-o"][..]),
        ("xsel", &["--clipboard", "--output"][..]),
    ] {
        if let Ok(out) = Command::new(cmd).args(args).output() {
            if out.status.success() {
                return Some(String::from_utf8_lossy(&out.stdout).into_owned());
            }
        }
    }
    None
}

/// Minimal zero-dep Base64 encoder (used for OSC 52 and Kitty graphics protocol).
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kitty_and_legacy_keys() {
        let mut buf = b"\x1b[27u\x1b[115;9u\x1b[122;10u\x1b[47;5u\x1b[1;2D\x1b[Z".to_vec();
        let evs = parse_events(&mut buf);
        assert!(buf.is_empty());
        assert_eq!(evs.len(), 6);
        assert_eq!(evs[0], Event::Key(Key::Esc, Modifiers::default()));
        assert_eq!(
            evs[1],
            Event::Key(Key::Char('s'), Modifiers { cmd: true, ..Default::default() })
        );
        assert_eq!(
            evs[2],
            Event::Key(
                Key::Char('z'),
                Modifiers {
                    shift: true,
                    cmd: true,
                    ..Default::default()
                }
            )
        );
        assert_eq!(
            evs[3],
            Event::Key(Key::Char('/'), Modifiers { ctrl: true, ..Default::default() })
        );
        assert_eq!(
            evs[4],
            Event::Key(Key::Left, Modifiers { shift: true, ..Default::default() })
        );
        assert_eq!(
            evs[5],
            Event::Key(Key::Tab, Modifiers { shift: true, ..Default::default() })
        );
    }

    #[test]
    fn test_sgr_mouse_and_osc_theme() {
        let mut buf = b"\x1b[<0;10;5M\x1b[<35;12;6M\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b]10;rgb:1111/2222/3333\x07\x1b[?997;2n".to_vec();
        let evs = parse_events(&mut buf);
        assert_eq!(evs.len(), 5);
        assert_eq!(
            evs[0],
            Event::Mouse {
                kind: MouseKind::Down(MouseBtn::Left),
                col: 9,
                row: 4,
                mods: Modifiers::default()
            }
        );
        assert_eq!(
            evs[1],
            Event::Mouse {
                kind: MouseKind::Move,
                col: 11,
                row: 5,
                mods: Modifiers::default()
            }
        );
        assert_eq!(
            evs[2],
            Event::ThemeColor {
                is_bg: true,
                rgb: Rgb(255, 255, 255)
            }
        );
        assert_eq!(
            evs[3],
            Event::ThemeColor {
                is_bg: false,
                rgb: Rgb(0x11, 0x22, 0x33)
            }
        );
        assert_eq!(evs[4], Event::ColorScheme { light: true });
    }

    #[test]
    fn test_bracketed_paste_and_partial() {
        let mut buf = b"\x1b[200~hello\r\nworld\x1b[201~x\x1b[1;".to_vec();
        let evs = parse_events(&mut buf);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0], Event::Paste("hello\nworld".to_string()));
        assert_eq!(evs[1], Event::Key(Key::Char('x'), Modifiers::default()));
        assert_eq!(buf, b"\x1b[1;");
    }

    #[test]
    fn test_split_esc_does_not_tear_scroll() {
        let mut buf = b"\x1b[<65;40;12M\x1b".to_vec();
        let evs1 = parse_events_opts(&mut buf, true);
        assert_eq!(evs1.len(), 1);
        assert_eq!(buf, b"\x1b");
        buf.extend_from_slice(b"[<65;40;12M");
        let evs2 = parse_events_opts(&mut buf, true);
        assert_eq!(evs2.len(), 1);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_base64() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b"rex"), "cmV4");
    }

    #[test]
    fn test_kitty_full_flags_modifiers_releases_and_shifted_text() {
        // Standalone Left Shift down/up, Left Cmd down/up, arrow release ignored,
        // shifted text (flag 16), shifted alternate key (flag 4), ASCII fallback, and FocusOut
        let mut buf = b"\x1b[57441;2u\x1b[57441;1:3u\x1b[57444;9u\x1b[57444;1:3u\x1b[1;1:3D\x1b[49:33;2;33u\x1b[57:40;2u\x1b[47;2u\x1b[O".to_vec();
        let evs = parse_events(&mut buf);
        assert!(buf.is_empty());
        assert_eq!(
            evs,
            vec![
                Event::ModifierKey { key: ModKey::LeftShift, pressed: true },
                Event::ModifierKey { key: ModKey::LeftShift, pressed: false },
                Event::ModifierKey { key: ModKey::LeftCmd, pressed: true },
                Event::ModifierKey { key: ModKey::LeftCmd, pressed: false },
                Event::Key(Key::Char('!'), Modifiers::default()),
                Event::Key(Key::Char('('), Modifiers::default()),
                Event::Key(Key::Char('?'), Modifiers::default()),
                Event::Focus(false),
            ]
        );
    }
}
