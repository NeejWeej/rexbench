//! Built-in, hardened, zero-dependency localhost Live Server with auto-reload.
//!
//! Security properties:
//! - Binds strictly to `127.0.0.1:0` (loopback only, ephemeral OS port).
//! - Accepts only `GET` and `HEAD`.
//! - Strict `Host` validation (`localhost[:port]`, `127.0.0.1[:port]`, `[::1][:port]`)
//!   to stop DNS rebinding while remaining compatible with Rex SSH port forwards.
//! - Requires `Origin` (if present) to match `http://<Host>`, allowlists `Sec-Fetch-Site`
//!   (`same-origin` | `none`), sends `Cross-Origin-Resource-Policy: same-origin`, and never
//!   sends permissive CORS headers.
//! - Strict path traversal, symlink escape (`canonicalize` + `starts_with`), dotfile (`.env`, `.git`, …),
//!   and secret-key file blocking; opens with `O_NOFOLLOW | O_NONBLOCK` and validates `fstat`
//!   to prevent TOCTOU symlink swaps and FIFO hangs.
//! - Bounded concurrent connections, total header deadline (anti-Slowloris), header/URI caps,
//!   and strict RFC 9110/9112 header validation.
//! - Stops instantaneously and releases the port as soon as `LiveServer` is dropped.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_HEADER_LINES: usize = 64;
const MAX_URI_BYTES: usize = 2048;
const MAX_HTML_INJECT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SERVE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_WATCHED_FILES: usize = 256;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const WATCH_INTERVAL: Duration = Duration::from_millis(800);
const WATCH_IDLE_INTERVAL: Duration = Duration::from_millis(2000);
const LONG_POLL_TIMEOUT: Duration = Duration::from_secs(15);

const RELOAD_ENDPOINT: &str = "/__rexbench_reload";
const VIEW_ENDPOINT: &str = "/__rexbench_view";
const DIFF_ENDPOINT: &str = "/__rexbench_diff";
const MD_ENDPOINT: &str = "/__rexbench_md";
const MAX_MD_RENDER_BYTES: u64 = 2 * 1024 * 1024;
const VIEWER_CSP: &str = "Content-Security-Policy: default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'\r\n";
const MD_CSP: &str = "Content-Security-Policy: default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; img-src 'self' https:; style-src 'unsafe-inline' https://cdn.jsdelivr.net; script-src 'unsafe-inline' https://cdn.jsdelivr.net; font-src 'self' https://cdn.jsdelivr.net; connect-src 'self'\r\n";
const SVG_CSP: &str = "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox\r\n";

const RELOAD_SCRIPT: &str = concat!(
    "<script data-rexbench-live>",
    "(function(){",
    "var r=null,busy=false;",
    "function p(){",
    "if(busy||document.visibilityState==='hidden')return;",
    "busy=true;",
    "var u=r===null?'/__rexbench_reload':'/__rexbench_reload?since='+encodeURIComponent(r);",
    "fetch(u,{cache:'no-store'})",
    ".then(function(x){return x.ok?x.text():null;})",
    ".then(function(v){",
    "busy=false;",
    "if(!v){setTimeout(p,1500);return;}",
    "if(r===null){r=v;p();}",
    "else if(v!==r){location.reload();}",
    "else{p();}",
    "}).catch(function(){busy=false;setTimeout(p,2000);});",
    "}",
    "document.addEventListener('visibilitychange',function(){if(document.visibilityState==='visible')p();});",
    "p();",
    "})();",
    "</script>"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            mtime: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

struct SharedState {
    root: PathBuf,
    stop: AtomicBool,
    stop_mu: Mutex<bool>,
    stop_cv: Condvar,
    revision: AtomicU64,
    rev_mu: Mutex<u64>,
    rev_cv: Condvar,
    active_conns: AtomicUsize,
    watched: Mutex<HashMap<PathBuf, FileStamp>>,
}

impl SharedState {
    fn bump_revision(&self) {
        let next = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut g) = self.rev_mu.lock() {
            *g = next;
            self.rev_cv.notify_all();
        }
    }

    fn wait_for_revision_change(&self, since: u64, timeout: Duration) -> u64 {
        let cur = self.revision.load(Ordering::SeqCst);
        if cur != since || self.stop.load(Ordering::SeqCst) {
            return cur;
        }
        let deadline = Instant::now() + timeout;
        let Ok(mut g) = self.rev_mu.lock() else {
            return self.revision.load(Ordering::SeqCst);
        };
        while *g == since && !self.stop.load(Ordering::SeqCst) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (ng, res) = match self.rev_cv.wait_timeout(g, rem) {
                Ok(pair) => pair,
                Err(e) => e.into_inner(),
            };
            g = ng;
            if res.timed_out() {
                break;
            }
        }
        self.revision.load(Ordering::SeqCst)
    }

    fn has_watched(&self) -> bool {
        self.watched.lock().map(|m| !m.is_empty()).unwrap_or(false)
    }

    fn watch_file(&self, canon_path: &Path) {
        let Some(stamp) = FileStamp::of(canon_path) else {
            return;
        };
        if let Ok(mut map) = self.watched.lock() {
            if map.len() >= MAX_WATCHED_FILES && !map.contains_key(canon_path) {
                return;
            }
            map.insert(canon_path.to_path_buf(), stamp);
        }
    }

    fn poll_watched(&self) {
        let entries: Vec<(PathBuf, FileStamp)> = match self.watched.lock() {
            Ok(map) => map.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            Err(_) => return,
        };
        let mut changed = false;
        let mut updates: Vec<(PathBuf, Option<FileStamp>)> = Vec::new();
        for (path, old_stamp) in entries {
            let cur = FileStamp::of(&path);
            if cur != Some(old_stamp) {
                changed = true;
                updates.push((path, cur));
            }
        }
        if changed {
            if let Ok(mut map) = self.watched.lock() {
                for (path, cur) in updates {
                    match cur {
                        Some(st) => {
                            map.insert(path, st);
                        }
                        None => {
                            map.remove(&path);
                        }
                    }
                }
            }
            self.bump_revision();
        }
    }
}

struct ConnGuard(Arc<SharedState>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.active_conns.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct LiveServer {
    port: u16,
    shared: Arc<SharedState>,
    accept_thread: Option<JoinHandle<()>>,
    watch_thread: Option<JoinHandle<()>>,
}

impl LiveServer {
    /// Start a loopback-only live server rooted at `root`.
    pub fn start(root: &Path) -> io::Result<Self> {
        let canon_root = fs::canonicalize(root)?;
        if !canon_root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "live server root is not a directory",
            ));
        }

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let _ = listener.set_nonblocking(true);

        let shared = Arc::new(SharedState {
            root: canon_root,
            stop: AtomicBool::new(false),
            stop_mu: Mutex::new(false),
            stop_cv: Condvar::new(),
            revision: AtomicU64::new(1),
            rev_mu: Mutex::new(1),
            rev_cv: Condvar::new(),
            active_conns: AtomicUsize::new(0),
            watched: Mutex::new(HashMap::new()),
        });

        let accept_shared = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name("rb-live-accept".into())
            .spawn(move || {
                use std::os::unix::io::AsRawFd;
                let fd = listener.as_raw_fd();
                while !accept_shared.stop.load(Ordering::SeqCst) {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if accept_shared.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if ready <= 0 {
                        continue;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            if accept_shared.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            let prev = accept_shared.active_conns.fetch_add(1, Ordering::SeqCst);
                            if prev >= MAX_CONCURRENT_CONNS {
                                accept_shared.active_conns.fetch_sub(1, Ordering::SeqCst);
                                drop(stream);
                                continue;
                            }
                            let guard = ConnGuard(Arc::clone(&accept_shared));
                            let conn_shared = Arc::clone(&accept_shared);
                            let spawn_res = thread::Builder::new()
                                .name("rb-live-conn".into())
                                .spawn(move || {
                                    let _guard = guard;
                                    handle_connection(stream, &conn_shared);
                                });
                            if spawn_res.is_err() {
                                // `guard` was moved into closure and dropped on error, releasing slot.
                                thread::sleep(Duration::from_millis(50));
                            }
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(_) => {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })?;

        let watch_shared = Arc::clone(&shared);
        let watch_thread = thread::Builder::new()
            .name("rb-live-watch".into())
            .spawn(move || {
                let Ok(mut stopped) = watch_shared.stop_mu.lock() else {
                    return;
                };
                while !*stopped && !watch_shared.stop.load(Ordering::SeqCst) {
                    let wait = if watch_shared.has_watched() {
                        WATCH_INTERVAL
                    } else {
                        WATCH_IDLE_INTERVAL
                    };
                    let (guard, _) = match watch_shared.stop_cv.wait_timeout(stopped, wait) {
                        Ok(res) => res,
                        Err(e) => e.into_inner(),
                    };
                    stopped = guard;
                    if *stopped || watch_shared.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    drop(stopped);
                    watch_shared.poll_watched();
                    stopped = match watch_shared.stop_mu.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
            })?;

        Ok(Self {
            port,
            shared,
            accept_thread: Some(accept_thread),
            watch_thread: Some(watch_thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Notify connected browsers immediately (e.g. right after `rb-editor` saves).
    pub fn notify_change(&self) {
        self.shared.bump_revision();
    }

    /// Build a safe `http://127.0.0.1:<port>/<rel>` URL for a file inside the workspace.
    /// Returns `None` if the file is outside the workspace or blocked (e.g., dotfile).
    pub fn url_for_file(&self, path: &Path) -> Option<String> {
        let encoded = self.encoded_rel_path(path)?;
        Some(format!("http://127.0.0.1:{}{encoded}", self.port))
    }

    fn encoded_rel_path(&self, path: &Path) -> Option<String> {
        let canon = fs::canonicalize(path).ok()?;
        let rel = canon.strip_prefix(&self.shared.root).ok()?;
        let mut encoded = String::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(os) => {
                    let s = os.to_str()?;
                    if is_blocked_segment(s) {
                        return None;
                    }
                    encoded.push('/');
                    encoded.push_str(&percent_encode_segment(s));
                }
                _ => return None,
            }
        }
        if encoded.is_empty() {
            encoded.push('/');
        }
        Some(encoded)
    }

    /// Build the best preview URL for `path`:
    /// - HTML opens directly at `/<rel>` (with live-reload injected).
    /// - Markdown opens in `/__rexbench_md?path=<rel>` (with KaTeX math & live-reload).
    /// - GIFs, images, SVGs, and videos open in `/__rexbench_view?path=<rel>` (with zoom/bg/live-reload).
    pub fn url_for_preview(&self, path: &Path) -> Option<String> {
        if Self::is_markdown(path) {
            let encoded = self.encoded_rel_path(path)?;
            let rel = encoded.trim_start_matches('/');
            if rel.is_empty() {
                return None;
            }
            Some(format!(
                "http://127.0.0.1:{}{MD_ENDPOINT}?path={rel}",
                self.port
            ))
        } else if Self::is_media(path) {
            let encoded = self.encoded_rel_path(path)?;
            let rel = encoded.trim_start_matches('/');
            if rel.is_empty() {
                return None;
            }
            Some(format!(
                "http://127.0.0.1:{}{VIEW_ENDPOINT}?path={rel}",
                self.port
            ))
        } else {
            self.url_for_file(path)
        }
    }

    /// Build a browser Git Diff viewer URL (`/__rexbench_diff`), optionally focused on one file/base ref.
    pub fn url_for_diff(&self, rel_file: Option<&str>, base_ref: Option<&str>) -> String {
        let mut url = format!("http://127.0.0.1:{}{DIFF_ENDPOINT}", self.port);
        let mut sep = '?';
        if let Some(f) = rel_file.filter(|s| crate::webdiff::is_safe_diff_rel_path(s)) {
            url.push(sep);
            url.push_str("file=");
            url.push_str(&crate::webdiff::encode_query_val(f));
            sep = '&';
        }
        if let Some(b) = base_ref.filter(|s| crate::webdiff::is_valid_git_ref(s)) {
            url.push(sep);
            url.push_str("base=");
            url.push_str(&crate::webdiff::encode_query_val(b));
        }
        url
    }

    pub fn root_url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// Check if `path` is a Markdown document viewable via `/__rexbench_md`.
    pub fn is_markdown(path: &Path) -> bool {
        matches!(
            path.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("md" | "markdown" | "mdx" | "mkd")
        )
    }

    /// Check if `path` is a browser-viewable media asset (GIF, PNG, JPG, WebP, AVIF, SVG, BMP, ICO, MP4, WebM).
    pub fn is_media(path: &Path) -> bool {
        matches!(
            path.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("gif" | "png" | "jpg" | "jpeg" | "webp" | "avif" | "bmp" | "ico" | "svg" | "mp4" | "webm")
        )
    }

    /// Check if `path` is a previewable web document, Markdown doc, or media asset.
    pub fn is_previewable(path: &Path) -> bool {
        matches!(
            path.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("html" | "htm")
        ) || Self::is_markdown(path)
            || Self::is_media(path)
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Ok(mut stopped) = self.shared.stop_mu.lock() {
            *stopped = true;
            self.shared.stop_cv.notify_all();
        }
        if let Ok(_g) = self.shared.rev_mu.lock() {
            self.shared.rev_cv.notify_all();
        }
        // Wake `poll()` on the listener immediately via a short loopback nudge.
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(80));
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.watch_thread.take() {
            let _ = h.join();
        }
        #[cfg(not(test))]
        crate::rex::close_forwards_for_port(self.port);
    }
}

fn handle_connection(mut stream: TcpStream, state: &SharedState) {
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let deadline = Instant::now() + IO_TIMEOUT;

    // Read HTTP request head up to `\r\n\r\n` with strict byte limit AND total deadline (anti-Slowloris).
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            let _ = write_error(&mut stream, 431, "Request Header Fields Too Large", false);
            return;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            let _ = write_error(&mut stream, 408, "Request Timeout", false);
            return;
        };
        if rem.is_zero() {
            let _ = write_error(&mut stream, 408, "Request Timeout", false);
            return;
        }
        let _ = stream.set_read_timeout(Some(rem));
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                let take = n.min(MAX_HEADER_BYTES - buf.len());
                buf.extend_from_slice(&chunk[..take]);
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
                if buf.len() >= MAX_HEADER_BYTES {
                    let _ = write_error(&mut stream, 431, "Request Header Fields Too Large", false);
                    return;
                }
            }
            Err(_) => return,
        }
    };

    let Ok(head_str) = std::str::from_utf8(&buf[..head_end]) else {
        let _ = write_error(&mut stream, 400, "Bad Request", false);
        return;
    };

    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        let _ = write_error(&mut stream, 400, "Bad Request", false);
        return;
    };
    if has_bad_ctl(req_line, false) {
        let _ = write_error(&mut stream, 400, "Bad Request", false);
        return;
    }

    let mut parts = req_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        let _ = write_error(&mut stream, 400, "Bad Request", false);
        return;
    };

    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        let _ = write_error(&mut stream, 400, "Bad Request", false);
        return;
    }

    if target.len() > MAX_URI_BYTES {
        let _ = write_error(&mut stream, 414, "URI Too Long", false);
        return;
    }

    if method != "GET" && method != "HEAD" {
        let _ = write_method_not_allowed(&mut stream);
        return;
    }
    let is_head = method == "HEAD";

    // Parse & validate headers strictly per RFC 9110 / 9112.
    let mut host: Option<&str> = None;
    let mut origin: Option<&str> = None;
    let mut sec_fetch_site: Option<&str> = None;
    let mut header_count = 0usize;

    for line in lines {
        if line.is_empty() {
            let _ = write_error(&mut stream, 400, "Bad Request", is_head);
            return;
        }
        if has_bad_ctl(line, true) {
            let _ = write_error(&mut stream, 400, "Bad Request", is_head);
            return;
        }
        header_count += 1;
        if header_count > MAX_HEADER_LINES {
            let _ = write_error(&mut stream, 431, "Request Header Fields Too Large", is_head);
            return;
        }
        let Some((name, raw_val)) = line.split_once(':') else {
            let _ = write_error(&mut stream, 400, "Bad Request", is_head);
            return;
        };
        // RFC 9112 §5.1: no whitespace allowed between field name and colon; valid tchar token only.
        if !is_valid_header_name(name) {
            let _ = write_error(&mut stream, 400, "Bad Request", is_head);
            return;
        }
        let val = raw_val.trim_matches(|c| c == ' ' || c == '\t');
        if name.eq_ignore_ascii_case("host") {
            if host.is_some() {
                let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                return;
            }
            host = Some(val);
        } else if name.eq_ignore_ascii_case("origin") {
            if origin.is_some() {
                let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                return;
            }
            origin = Some(val);
        } else if name.eq_ignore_ascii_case("sec-fetch-site") {
            if sec_fetch_site.is_some() {
                let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                return;
            }
            sec_fetch_site = Some(val);
        }
    }

    // Host header is mandatory (even for HTTP/1.0) and must be loopback.
    let Some(host_val) = host else {
        let _ = write_error(&mut stream, 400, "Bad Request", is_head);
        return;
    };
    if !is_allowed_host(host_val) {
        let _ = write_error(&mut stream, 403, "Forbidden", is_head);
        return;
    }

    // Reject cross-origin Origin (must exactly match http://<Host>, SSH-forward compatible).
    if let Some(orig) = origin {
        if !is_origin_matching_host(orig, host_val) {
            let _ = write_error(&mut stream, 403, "Forbidden", is_head);
            return;
        }
    }
    // Allowlist Sec-Fetch-Site strictly to same-origin or direct navigation (`none`).
    if let Some(sfs) = sec_fetch_site {
        if !sfs.eq_ignore_ascii_case("same-origin") && !sfs.eq_ignore_ascii_case("none") {
            let _ = write_error(&mut stream, 403, "Forbidden", is_head);
            return;
        }
    }

    // Split path and query string (strip fragment).
    let no_frag = target.split('#').next().unwrap_or(target);
    let (raw_path, raw_query) = match no_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (no_frag, None),
    };
    if !raw_path.starts_with('/') {
        let _ = write_error(&mut stream, 400, "Bad Request", is_head);
        return;
    }

    // Live-reload endpoint: immediate when `?since=` is omitted, zero-CPU long-poll when `?since=N` is passed!
    if raw_path == RELOAD_ENDPOINT {
        let rev_num = if let Some(since) = query_param(raw_query, "since").and_then(|s| s.parse::<u64>().ok()) {
            state.wait_for_revision_change(since, LONG_POLL_TIMEOUT)
        } else {
            state.revision.load(Ordering::SeqCst)
        };
        let rev = rev_num.to_string();
        let _ = write_bytes_response(
            &mut stream,
            "200 OK",
            "text/plain; charset=utf-8",
            rev.as_bytes(),
            is_head,
            false,
        );
        return;
    }

    // Built-in live-reloading Markdown + KaTeX browser viewer.
    if raw_path == MD_ENDPOINT {
        let Some(raw_rel) = query_param(raw_query, "path") else {
            let _ = write_error(&mut stream, 400, "Bad Request", is_head);
            return;
        };
        let req_path = format!("/{}", raw_rel.trim_start_matches('/'));
        let resolved = match resolve_safe_path(&state.root, &req_path) {
            Ok(p) => p,
            Err(PathErr::BadRequest) => {
                let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                return;
            }
            Err(PathErr::Forbidden) => {
                let _ = write_error(&mut stream, 403, "Forbidden", is_head);
                return;
            }
            Err(PathErr::NotFound) => {
                let _ = write_error(&mut stream, 404, "Not Found", is_head);
                return;
            }
        };
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&resolved)
        {
            Ok(f) => f,
            Err(e) => {
                match e.raw_os_error() {
                    Some(code) if code == libc::ELOOP || code == libc::EACCES => {
                        let _ = write_error(&mut stream, 403, "Forbidden", is_head);
                    }
                    _ => {
                        let _ = write_error(&mut stream, 404, "Not Found", is_head);
                    }
                }
                return;
            }
        };
        let Ok(meta) = file.metadata() else {
            let _ = write_error(&mut stream, 404, "Not Found", is_head);
            return;
        };
        if !meta.is_file() {
            let _ = write_error(&mut stream, 403, "Forbidden", is_head);
            return;
        }
        if meta.len() > MAX_MD_RENDER_BYTES {
            let _ = write_error(&mut stream, 413, "Payload Too Large", is_head);
            return;
        }
        let mut raw_bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
        let Ok(_) = file.take(MAX_MD_RENDER_BYTES + 1).read_to_end(&mut raw_bytes) else {
            let _ = write_error(&mut stream, 404, "Not Found", is_head);
            return;
        };
        if (raw_bytes.len() as u64) > MAX_MD_RENDER_BYTES {
            let _ = write_error(&mut stream, 413, "Payload Too Large", is_head);
            return;
        }
        state.watch_file(&resolved);
        let rel_display = resolved
            .strip_prefix(&state.root)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .replace('\\', "/");
        let mut raw_url = String::new();
        for seg in rel_display.split('/') {
            if !seg.is_empty() {
                raw_url.push('/');
                raw_url.push_str(&percent_encode_segment(seg));
            }
        }
        let md_src = String::from_utf8_lossy(&raw_bytes);
        let html = crate::webdiff::render_markdown_browser_html(
            &rel_display,
            &raw_url,
            &md_src,
            RELOAD_SCRIPT,
        );
        let _ = write_bytes_response_csp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            html.as_bytes(),
            is_head,
            MD_CSP,
        );
        return;
    }

    // Built-in animated GIF / image / media viewer.
    if raw_path == VIEW_ENDPOINT {
        let Some(raw_rel) = query_param(raw_query, "path") else {
            let _ = write_error(&mut stream, 400, "Bad Request", is_head);
            return;
        };
        let req_path = format!("/{}", raw_rel.trim_start_matches('/'));
        let resolved = match resolve_safe_path(&state.root, &req_path) {
            Ok(p) => p,
            Err(PathErr::BadRequest) => {
                let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                return;
            }
            Err(PathErr::Forbidden) => {
                let _ = write_error(&mut stream, 403, "Forbidden", is_head);
                return;
            }
            Err(PathErr::NotFound) => {
                let _ = write_error(&mut stream, 404, "Not Found", is_head);
                return;
            }
        };
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&resolved)
        {
            Ok(f) => f,
            Err(e) => {
                match e.raw_os_error() {
                    Some(code) if code == libc::ELOOP || code == libc::EACCES => {
                        let _ = write_error(&mut stream, 403, "Forbidden", is_head);
                    }
                    _ => {
                        let _ = write_error(&mut stream, 404, "Not Found", is_head);
                    }
                }
                return;
            }
        };
        let Ok(meta) = file.metadata() else {
            let _ = write_error(&mut stream, 404, "Not Found", is_head);
            return;
        };
        if !meta.is_file() {
            let _ = write_error(&mut stream, 403, "Forbidden", is_head);
            return;
        }
        if meta.len() > MAX_SERVE_BYTES {
            let _ = write_error(&mut stream, 413, "Payload Too Large", is_head);
            return;
        }
        state.watch_file(&resolved);
        let rel_display = resolved
            .strip_prefix(&state.root)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .replace('\\', "/");
        let mut raw_url = String::new();
        for seg in rel_display.split('/') {
            if !seg.is_empty() {
                raw_url.push('/');
                raw_url.push_str(&percent_encode_segment(seg));
            }
        }
        let mime = mime_for_path(&resolved);
        let dims = crate::webdiff::media_dimensions_from_file(&mut file);
        let html = crate::webdiff::render_media_viewer_html(
            &rel_display,
            &raw_url,
            mime,
            meta.len(),
            dims,
            RELOAD_SCRIPT,
        );
        let _ = write_bytes_response_csp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            html.as_bytes(),
            is_head,
            VIEWER_CSP,
        );
        return;
    }

    // Built-in read-only Git Diff browser viewer (Split & Unified, word highlights, auto-reload).
    if raw_path == DIFF_ENDPOINT {
        let file_param = match query_param(raw_query, "file") {
            Some(raw_f) => {
                let Some(dec) = percent_decode_once(raw_f) else {
                    let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                    return;
                };
                if !crate::webdiff::is_safe_diff_rel_path(&dec) {
                    let _ = write_error(&mut stream, 403, "Forbidden", is_head);
                    return;
                }
                Some(dec)
            }
            None => None,
        };
        let base_param = match query_param(raw_query, "base") {
            Some(raw_b) => {
                let Some(dec) = percent_decode_once(raw_b) else {
                    let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                    return;
                };
                if !crate::webdiff::is_valid_git_ref(&dec) {
                    let _ = write_error(&mut stream, 400, "Bad Request", is_head);
                    return;
                }
                Some(dec)
            }
            None => None,
        };
        // Watch git state so staging/committing/checkout refreshes the browser diff too.
        if let Some(top) = crate::git::toplevel(&state.root) {
            let git_dir = top.join(".git");
            if git_dir.is_dir() {
                state.watch_file(&git_dir.join("index"));
                state.watch_file(&git_dir.join("HEAD"));
            }
        }
        let (html, watched) = crate::webdiff::render_git_diff_html(
            &state.root,
            file_param.as_deref(),
            base_param.as_deref(),
            RELOAD_SCRIPT,
        );
        for p in watched {
            state.watch_file(&p);
        }
        let _ = write_bytes_response_csp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            html.as_bytes(),
            is_head,
            VIEWER_CSP,
        );
        return;
    }

    // Resolve and strictly validate filesystem path inside `state.root`.
    let resolved = match resolve_safe_path(&state.root, raw_path) {
        Ok(p) => p,
        Err(PathErr::BadRequest) => {
            let _ = write_error(&mut stream, 400, "Bad Request", is_head);
            return;
        }
        Err(PathErr::Forbidden) => {
            let _ = write_error(&mut stream, 403, "Forbidden", is_head);
            return;
        }
        Err(PathErr::NotFound) => {
            let _ = write_error(&mut stream, 404, "Not Found", is_head);
            return;
        }
    };

    // Open once with O_NOFOLLOW | O_NONBLOCK and inspect fstat on the open file descriptor
    // to eliminate TOCTOU symlink swaps and blocking on FIFOs/devices.
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&resolved)
    {
        Ok(f) => f,
        Err(e) => {
            match e.raw_os_error() {
                Some(code) if code == libc::ELOOP || code == libc::EACCES => {
                    let _ = write_error(&mut stream, 403, "Forbidden", is_head);
                }
                _ => {
                    let _ = write_error(&mut stream, 404, "Not Found", is_head);
                }
            }
            return;
        }
    };

    let Ok(meta) = file.metadata() else {
        let _ = write_error(&mut stream, 404, "Not Found", is_head);
        return;
    };
    if !meta.is_file() {
        let _ = write_error(&mut stream, 403, "Forbidden", is_head);
        return;
    }
    let file_len = meta.len();
    if file_len > MAX_SERVE_BYTES {
        let _ = write_error(&mut stream, 413, "Payload Too Large", is_head);
        return;
    }

    state.watch_file(&resolved);

    let mime = mime_for_path(&resolved);
    let is_html = matches!(
        resolved
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("html" | "htm")
    );

    if is_html && file_len <= MAX_HTML_INJECT_BYTES {
        let mut raw_bytes = Vec::with_capacity((file_len as usize).min(64 * 1024));
        let Ok(_) = file.take(MAX_HTML_INJECT_BYTES + 1).read_to_end(&mut raw_bytes) else {
            let _ = write_error(&mut stream, 404, "Not Found", is_head);
            return;
        };
        if (raw_bytes.len() as u64) > MAX_HTML_INJECT_BYTES {
            let _ = write_error(&mut stream, 413, "Payload Too Large", is_head);
            return;
        }
        let body = inject_reload_script(&raw_bytes);
        let _ = write_bytes_response(&mut stream, "200 OK", mime, &body, is_head, false);
    } else {
        let _ = write_stream_response(&mut stream, mime, file_len, &mut file, is_head);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PathErr {
    BadRequest,
    Forbidden,
    NotFound,
}

fn resolve_safe_path(canon_root: &Path, raw_path: &str) -> Result<PathBuf, PathErr> {
    if raw_path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
        return Err(PathErr::BadRequest);
    }
    let decoded = percent_decode_once(raw_path).ok_or(PathErr::BadRequest)?;
    if decoded.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
        return Err(PathErr::BadRequest);
    }

    let mut candidate = canon_root.to_path_buf();
    for seg in decoded.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(PathErr::Forbidden);
        }
        if is_blocked_segment(seg) {
            return Err(PathErr::Forbidden);
        }
        candidate.push(seg);
    }

    let mut canon_target = fs::canonicalize(&candidate).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => PathErr::NotFound,
        io::ErrorKind::PermissionDenied => PathErr::Forbidden,
        _ => PathErr::NotFound,
    })?;

    if !canon_target.starts_with(canon_root) {
        return Err(PathErr::Forbidden);
    }

    if canon_target.is_dir() {
        let idx = canon_target.join("index.html");
        canon_target = fs::canonicalize(&idx).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => PathErr::NotFound,
            io::ErrorKind::PermissionDenied => PathErr::Forbidden,
            _ => PathErr::NotFound,
        })?;
        if !canon_target.starts_with(canon_root) {
            return Err(PathErr::Forbidden);
        }
    }

    // Re-verify canonicalized relative components to catch symlinks to hidden/secret files
    // inside the repo (e.g., `public/link -> ../.env`).
    let rel = canon_target
        .strip_prefix(canon_root)
        .map_err(|_| PathErr::Forbidden)?;
    for comp in rel.components() {
        match comp {
            Component::Normal(os) => {
                let Some(s) = os.to_str() else {
                    return Err(PathErr::Forbidden);
                };
                if is_blocked_segment(s) {
                    return Err(PathErr::Forbidden);
                }
            }
            _ => return Err(PathErr::Forbidden),
        }
    }

    Ok(canon_target)
}

fn is_blocked_segment(seg: &str) -> bool {
    if seg.starts_with('.') {
        return true;
    }
    let lower = seg.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | "authorized_keys"
            | "known_hosts"
            | "credentials"
            | "credentials.json"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "secrets.toml"
            | "terraform.tfstate"
            | "terraform.tfstate.backup"
    ) || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".p12")
        || lower.ends_with(".pfx")
        || lower.ends_with(".p8")
        || lower.ends_with(".jks")
        || lower.ends_with(".keystore")
        || lower.ends_with(".kdbx")
        || lower.ends_with(".ppk")
        || lower.ends_with(".ovpn")
        || lower.ends_with(".env")
        || lower.ends_with(".tfvars")
        || lower.ends_with(".secret")
}

fn has_bad_ctl(s: &str, allow_htab: bool) -> bool {
    s.bytes().any(|b| {
        if allow_htab && b == b'\t' {
            false
        } else {
            b < 0x20 || b == 0x7f
        }
    })
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                        | b'_' | b'`' | b'|' | b'~'
                )
        })
}

fn is_allowed_host(host: &str) -> bool {
    if host.is_empty()
        || host
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'@' || b == b'/' || b == b'\\')
    {
        return false;
    }
    if let Some(rest) = host.strip_prefix("[::1]") {
        return rest.is_empty() || is_valid_colon_port(rest);
    }
    let (name, port_part) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    let ok_name = name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1";
    if !ok_name {
        return false;
    }
    match port_part {
        None => true,
        Some(p) => is_valid_port(p),
    }
}

fn is_origin_matching_host(origin: &str, host_val: &str) -> bool {
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    is_allowed_host(rest) && rest.eq_ignore_ascii_case(host_val)
}

fn is_valid_colon_port(s: &str) -> bool {
    s.strip_prefix(':').is_some_and(is_valid_port)
}

fn is_valid_port(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 5
        && p.bytes().all(|b| b.is_ascii_digit())
        && p.parse::<u16>().is_ok_and(|n| n > 0)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn percent_decode_once(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            let val = (hi << 4) | lo;
            if val == 0 {
                return None;
            }
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn inject_reload_script(raw: &[u8]) -> Vec<u8> {
    let needle = b"</body>";
    if raw.len() >= needle.len() {
        for i in (0..=raw.len() - needle.len()).rev() {
            if raw[i..i + needle.len()].eq_ignore_ascii_case(needle) {
                let mut out = Vec::with_capacity(raw.len() + RELOAD_SCRIPT.len());
                out.extend_from_slice(&raw[..i]);
                out.extend_from_slice(RELOAD_SCRIPT.as_bytes());
                out.extend_from_slice(&raw[i..]);
                return out;
            }
        }
    }
    let mut out = Vec::with_capacity(raw.len() + RELOAD_SCRIPT.len());
    out.extend_from_slice(raw);
    out.extend_from_slice(RELOAD_SCRIPT.as_bytes());
    out
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("xml") => "application/xml; charset=utf-8",
        Some("txt" | "md") => "text/plain; charset=utf-8",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        _ => "application/octet-stream",
    }
}

fn query_param<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key && !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn write_bytes_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    is_head: bool,
    strict_csp: bool,
) -> io::Result<()> {
    let csp = if strict_csp {
        "Content-Security-Policy: default-src 'none'\r\n"
    } else {
        ""
    };
    write_bytes_response_csp(stream, status, content_type, body, is_head, csp)
}

fn write_bytes_response_csp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    is_head: bool,
    csp: &str,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: SAMEORIGIN\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Referrer-Policy: no-referrer\r\n\
         {csp}\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    if !is_head {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn write_stream_response(
    stream: &mut TcpStream,
    content_type: &str,
    len: u64,
    file: &mut File,
    is_head: bool,
) -> io::Result<()> {
    let csp = if content_type == "image/svg+xml" {
        SVG_CSP
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {len}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: SAMEORIGIN\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Referrer-Policy: no-referrer\r\n\
         {csp}\
         Connection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    if !is_head {
        let mut buf = [0u8; 16 * 1024];
        let mut remaining = len;
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            stream.write_all(&buf[..n])?;
            remaining -= n as u64;
        }
    }
    stream.flush()
}

fn write_error(stream: &mut TcpStream, code: u16, reason: &str, is_head: bool) -> io::Result<()> {
    let status = format!("{code} {reason}");
    let body = format!("{code} {reason}\n");
    write_bytes_response(
        stream,
        &status,
        "text/plain; charset=utf-8",
        body.as_bytes(),
        is_head,
        true,
    )
}

fn write_method_not_allowed(stream: &mut TcpStream) -> io::Result<()> {
    let body = b"405 Method Not Allowed\n";
    let head = format!(
        "HTTP/1.1 405 Method Not Allowed\r\n\
         Allow: GET, HEAD\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'none'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn send_raw_http(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        resp
    }

    #[test]
    fn test_host_and_origin_validation() {
        assert!(is_allowed_host("localhost"));
        assert!(is_allowed_host("localhost:8080"));
        assert!(is_allowed_host("127.0.0.1:41234"));
        assert!(is_allowed_host("[::1]:3000"));
        assert!(is_allowed_host("[::1]"));

        assert!(!is_allowed_host(""));
        assert!(!is_allowed_host("evil.com"));
        assert!(!is_allowed_host("localhost.evil.com"));
        assert!(!is_allowed_host("127.0.0.1.evil.com:80"));
        assert!(!is_allowed_host("localhost:0"));
        assert!(!is_allowed_host("localhost:99999"));
        assert!(!is_allowed_host("user@localhost:8080"));

        // Origin must match exact Host authority (prevents cross-port localhost attacks)
        assert!(is_origin_matching_host("http://localhost:54321", "localhost:54321"));
        assert!(is_origin_matching_host("http://127.0.0.1:8000", "127.0.0.1:8000"));
        assert!(!is_origin_matching_host("http://localhost:3000", "localhost:54321"));
        assert!(!is_origin_matching_host("https://evil.com", "localhost:54321"));
        assert!(!is_origin_matching_host("http://evil.com", "localhost:54321"));
    }

    #[test]
    fn test_live_server_security_and_reload() {
        let base = std::env::temp_dir().join(format!("rexbench-live-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("ws");
        let outside = base.join("outside.txt");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(&outside, "TOP_SECRET_OUTSIDE").unwrap();
        fs::write(root.join(".env"), "API_KEY=secret").unwrap();
        fs::write(root.join(".git/config"), "[core]").unwrap();
        fs::write(root.join("private.pem"), "PRIVATE KEY").unwrap();
        fs::write(root.join("terraform.tfstate"), "{}").unwrap();
        fs::write(root.join("index.html"), "<html><body><h1>Hello</h1></body></html>").unwrap();
        let _ = symlink(&outside, root.join("escape.txt"));
        let _ = symlink(root.join(".env"), root.join("sneaky.txt"));

        let srv = LiveServer::start(&root).unwrap();
        let p = srv.port();

        // 1. Valid GET serves HTML with live-reload script injected and security headers
        let r = send_raw_http(p, &format!("GET /index.html HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n"), "got: {r}");
        assert!(r.contains("X-Content-Type-Options: nosniff"));
        assert!(r.contains("Cross-Origin-Resource-Policy: same-origin"));
        assert!(r.contains("data-rexbench-live"));
        assert!(r.contains("<h1>Hello</h1>"));
        assert!(!r.contains("Access-Control-Allow-Origin"));

        // 2. Forwarded Mac port Host + matching Origin + Sec-Fetch-Site: same-origin works
        let r = send_raw_http(
            p,
            "GET / HTTP/1.1\r\nHost: localhost:54321\r\nOrigin: http://localhost:54321\r\nSec-Fetch-Site: same-origin\r\n\r\n",
        );
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n"));

        // 3. DNS rebinding / bad Host rejected
        let r = send_raw_http(p, "GET /index.html HTTP/1.1\r\nHost: evil.com\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 403 Forbidden\r\n"));

        // 4. Cross-site AND cross-port localhost Origin / Sec-Fetch-Site rejected
        for bad_hdr in [
            "Origin: https://evil.com",
            "Origin: http://127.0.0.1:9999",
            "Sec-Fetch-Site: cross-site",
            "Sec-Fetch-Site: same-site",
        ] {
            let r = send_raw_http(
                p,
                &format!("GET /index.html HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n{bad_hdr}\r\n\r\n"),
            );
            assert!(r.starts_with("HTTP/1.1 403 Forbidden\r\n"), "expected 403 for {bad_hdr}, got: {r}");
        }

        // Duplicate Sec-Fetch-Site or space-before-colon header rejected with 400
        let r = send_raw_http(
            p,
            &format!("GET /index.html HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Site: same-origin\r\n\r\n"),
        );
        assert!(r.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        let r = send_raw_http(
            p,
            &format!("GET /index.html HTTP/1.1\r\nHost : 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // 5. Traversal, dotfiles, symlinks, and secret files blocked
        for bad in [
            "/../outside.txt",
            "/%2e%2e/outside.txt",
            "/.env",
            "/.git/config",
            "/escape.txt",
            "/sneaky.txt",
            "/private.pem",
            "/terraform.tfstate",
        ] {
            let r = send_raw_http(p, &format!("GET {bad} HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"));
            assert!(
                r.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "expected 403 for {bad}, got: {r}"
            );
            assert!(!r.contains("TOP_SECRET_OUTSIDE"));
            assert!(!r.contains("API_KEY"));
        }

        // 6. POST rejected with 405; HEAD error has no body
        let r = send_raw_http(p, &format!("POST /index.html HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
        let r = send_raw_http(p, &format!("HEAD /missing.html HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(r.ends_with("\r\n\r\n"));

        // 7. Live-reload revision bumps on notify_change
        let r1 = send_raw_http(p, &format!("GET /__rexbench_reload HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"));
        srv.notify_change();
        let r2 = send_raw_http(p, &format!("GET /__rexbench_reload HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"));
        assert_ne!(r1, r2);

        // 8. Drop shuts down server cleanly and releases the port fast
        let t0 = Instant::now();
        drop(srv);
        assert!(t0.elapsed() < Duration::from_millis(500));
        let mut closed = false;
        for _ in 0..20 {
            if TcpStream::connect(("127.0.0.1", p)).is_err() {
                closed = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(closed, "port {p} remained open after LiveServer drop");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_media_viewer_and_git_diff_endpoints() {
        let base = std::env::temp_dir().join(format!(
            "rexbench-viewdiff-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Create a minimal GIF89a (64x32)
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&64u16.to_le_bytes());
        gif.extend_from_slice(&32u16.to_le_bytes());
        gif.extend_from_slice(&[0u8; 6]);
        fs::write(base.join("demo.gif"), &gif).unwrap();
        fs::write(base.join(".env"), "SECRET=123\n").unwrap();

        // Initialize a real git repo with one modified file containing XSS-like angle brackets
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&base)
                .status()
                .unwrap()
                .success()
        };
        assert!(run(&["init", "-q"]));
        assert!(run(&["config", "user.email", "test@example.com"]));
        assert!(run(&["config", "user.name", "Test"]));
        fs::write(base.join("app.rs"), "fn main() { let x = \"old\"; }\n").unwrap();
        assert!(run(&["add", "app.rs"]));
        assert!(run(&["commit", "-q", "-m", "init"]));
        fs::write(
            base.join("app.rs"),
            "fn main() { let x = \"<script>alert(1)</script>\"; }\n",
        )
        .unwrap();

        let srv = LiveServer::start(&base).unwrap();
        let p = srv.port();

        // 1. GIF viewer URL & response
        assert!(LiveServer::is_media(Path::new("demo.gif")));
        assert!(LiveServer::is_previewable(Path::new("demo.gif")));
        let view_url = srv.url_for_preview(&base.join("demo.gif")).unwrap();
        assert!(view_url.contains("/__rexbench_view?path=demo.gif"));

        let r = send_raw_http(
            p,
            &format!("GET /__rexbench_view?path=demo.gif HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n"), "got: {r}");
        assert!(r.contains("Content-Security-Policy: default-src 'none'"));
        assert!(r.contains("64 × 32"));
        assert!(r.contains(r#"<img id="media" src="/demo.gif""#));
        assert!(r.contains("data-rexbench-live"));

        // Raw GIF serves image/gif
        let r_raw = send_raw_http(
            p,
            &format!("GET /demo.gif HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r_raw.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r_raw.contains("Content-Type: image/gif\r\n"));

        // Media viewer rejects traversal and dotfiles
        for bad in ["../outside.gif", ".env", "%2e%2e/etc/passwd"] {
            let r_bad = send_raw_http(
                p,
                &format!("GET /__rexbench_view?path={bad} HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
            );
            assert!(
                r_bad.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "expected 403 for {bad}, got: {r_bad}"
            );
        }

        // 2. Git diff endpoint renders Split & Unified + escapes XSS + hides .env
        let r_diff = send_raw_http(
            p,
            &format!("GET /__rexbench_diff HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r_diff.starts_with("HTTP/1.1 200 OK\r\n"), "got: {r_diff}");
        assert!(r_diff.contains("diff-split"));
        assert!(r_diff.contains("diff-unified"));
        assert!(r_diff.contains("app.rs"));
        assert!(r_diff.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!r_diff.contains("<script>alert(1)</script>"));
        assert!(!r_diff.contains("SECRET=123"));
        assert!(!r_diff.contains(".env"));
        assert!(r_diff.contains("Preview ↗")); // demo.gif gets preview link in diff!

        // Single-file diff + bad file/base rejection
        let r_file = send_raw_http(
            p,
            &format!("GET /__rexbench_diff?file=app.rs HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r_file.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r_file.contains("← All files"));

        let r_env = send_raw_http(
            p,
            &format!("GET /__rexbench_diff?file=.env HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r_env.starts_with("HTTP/1.1 403 Forbidden\r\n"));

        let r_flag = send_raw_http(
            p,
            &format!("GET /__rexbench_diff?base=--exec=evil HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r_flag.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Symlink escape & secret symlink rejected in /__rexbench_diff
        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(base.join(".env"), base.join("sneaky_env.txt"));
            let r_sym = send_raw_http(
                p,
                &format!("GET /__rexbench_diff?file=sneaky_env.txt HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
            );
            assert!(r_sym.starts_with("HTTP/1.1 200 OK\r\n"));
            assert!(!r_sym.contains("SECRET=123"));
        }

        // Raw SVG gets sandbox CSP
        fs::write(base.join("icon.svg"), "<svg><script>alert(1)</script></svg>").unwrap();
        let r_svg = send_raw_http(
            p,
            &format!("GET /icon.svg HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
        );
        assert!(r_svg.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r_svg.contains("Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox"));

        drop(srv);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reload_long_poll_wakes_immediately_on_notify() {
        let base = std::env::temp_dir().join(format!("rb-live-lp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let srv = LiveServer::start(&base).unwrap();
        let p = srv.port();

        // Launch a long-poll request waiting for revision > 1 in a background thread
        let t0 = Instant::now();
        let handle = thread::spawn(move || {
            send_raw_http(
                p,
                &format!("GET /__rexbench_reload?since=1 HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
            )
        });
        thread::sleep(Duration::from_millis(40));
        srv.notify_change();
        let resp = handle.join().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2), "long-poll should wake immediately");
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp.ends_with("\r\n\r\n2"), "got: {resp:?}");

        drop(srv);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_markdown_browser_endpoint_katex_links_and_security() {
        let base = std::env::temp_dir().join(format!("rb-live-md-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("notes")).unwrap();
        fs::create_dir_all(base.join("docs")).unwrap();
        fs::write(base.join(".env"), "TOP_SECRET=1\n").unwrap();
        fs::write(
            base.join("notes/paper.md"),
            "# Three quantities and two length conventions\n\n\
             See [deadline](../docs/third-jump.md#three-quantities-and-two-length-conventions) and [xss](javascript:alert(1)).\n\n\
             Let $x=\\Omega$ and $B^x(l)$.\n\n\
             $$\n\\boxed{B^{0''}_{\\rm pf}(t)<L(t+a).} \\tag{1}\n$$\n\n\
             <script>alert('xss')</script>\n",
        )
        .unwrap();

        let srv = LiveServer::start(&base).unwrap();
        let p = srv.port();

        assert!(LiveServer::is_markdown(Path::new("notes/paper.md")));
        assert!(LiveServer::is_previewable(Path::new("notes/paper.md")));
        let url = srv.url_for_preview(&base.join("notes/paper.md")).unwrap();
        assert!(url.contains("/__rexbench_md?path=notes/paper.md"), "got {url}");

        let resp = send_raw_http(
            p,
            &format!(
                "GET /__rexbench_md?path=notes/paper.md HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"
            ),
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "got: {resp}");
        assert!(resp.contains("https://cdn.jsdelivr.net/npm/katex@0.16.11/dist/katex.min.js"));
        assert!(resp.contains("id=\"three-quantities-and-two-length-conventions\""));
        assert!(resp.contains(
            "href=\"/__rexbench_md?path=docs/third-jump.md#three-quantities-and-two-length-conventions\""
        ));
        assert!(!resp.contains("javascript:alert(1)"));
        assert!(resp.contains("data-tex=\"x=\\Omega\""));
        assert!(resp.contains("x = Ω"));
        assert!(resp.contains("B⁰′′_pf(t) &lt; L(t+a)."));
        assert!(resp.contains("(1)"));
        assert!(resp.contains("&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt;"));
        assert!(!resp.contains("<script>alert('xss')</script>"));
        assert!(resp.contains("data-rexbench-live"));

        // Must reject traversal and dotfiles
        for bad in ["../outside.md", ".env", "%2e%2e/etc/passwd"] {
            let r_bad = send_raw_http(
                p,
                &format!("GET /__rexbench_md?path={bad} HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n"),
            );
            assert!(
                r_bad.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "expected 403 for {bad}, got: {r_bad}"
            );
        }

        drop(srv);
        let _ = fs::remove_dir_all(&base);
    }
}
