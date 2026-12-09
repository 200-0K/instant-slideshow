//! LAN web view (`--serve`): browse and play the desktop's slideshows from a
//! phone or tablet on the same network.
//!
//! - Every data request needs the secret token (from `?k=`, the
//!   `X-Auth-Token` header, or the cookie the page sets).  It is generated
//!   once and kept in `web_token.txt` next to the settings, so a bookmark
//!   keeps working across restarts.
//! - Media is addressed as "session + position": the server resolves the
//!   file from its own playlist, so a URL can never name an arbitrary file.
//! - A playlist is built by the same collection code as the desktop, so the
//!   order and the saved positions agree.  Its `version` changes whenever
//!   position → file does; requests that carry a stale version are refused
//!   (409) instead of acting on whatever file the position names now.
//! - Formats browsers cannot show (TIFF, PCX, TGA, QOI, JPEG XL, camera raw,
//!   ...) are converted on the way out.  Videos are served with byte ranges
//!   so the browser can seek.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use image::ImageEncoder;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::collection::{Collection, Sort};
use crate::media::anim;
use crate::media::format::Format;
use crate::media::still;
use crate::store::{self, Session, SourceKind, Store};

pub const DEFAULT_PORT: u16 = 8765;
const COOKIE: &str = "istk";
const MAX_BODY: usize = 1 << 20;
const THREADS: usize = 8;
const MAX_PLAYLISTS: usize = 8;
/// A folder playlist is rescanned when opened again after this long.
const FOLDER_REFRESH: Duration = Duration::from_secs(300);
/// Converted pictures are scaled down to fit this (a phone needs no more).
const CONVERT_BOUND: (u32, u32) = (3840, 3840);
const PAGE: &str = include_str!("../assets/web_ui.html");
const FONT: &[u8] = include_bytes!("../fonts/Noto_Sans/NotoSans-Regular.ttf");
const FONT_URL: &str = "/fonts/NotoSans-Regular.ttf";
const CONFIG_SLOT: &str = r#"<script id="config" type="application/json">{}</script>"#;
const FORBIDDEN: &str = "forbidden - open the full URL printed by the server (it contains your token)";

pub struct Options {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
}

/// Serve until the process is stopped.
pub fn run(store: Store, opts: Options) -> Result<(), String> {
    let (token, origin) = match opts.token {
        Some(t) if valid_token(&t) => (t, "from --token".to_owned()),
        Some(_) => return Err("--token may only use the characters A-Z a-z 0-9 - _ . ~".into()),
        None => {
            let file = store.path().with_file_name("web_token.txt");
            (token_from(&file), format!("stored in {}", file.display()))
        }
    };
    let server = Server::http((opts.host.as_str(), opts.port))
        .map_err(|e| format!("Could not listen on {}:{}: {e} (is another copy already serving?)", opts.host, opts.port))?;
    println!("Instant Slideshow - web view");
    println!("Sessions from: {}\n", store.path().display());
    println!("Open on your phone (same network):");
    let hosts = if opts.host == "0.0.0.0" || opts.host == "::" { lan_addresses() } else { vec![opts.host.clone()] };
    for h in &hosts {
        println!("  http://{h}:{}/?k={token}", opts.port);
    }
    println!("\nToken: {token} ({origin})\nPress Ctrl+C to stop.");

    let shared = Arc::new(Shared { store, token, playlists: Mutex::new(VecDeque::new()) });
    let server = Arc::new(server);
    let workers: Vec<_> = (0..THREADS)
        .map(|i| {
            let (server, shared) = (server.clone(), shared.clone());
            std::thread::Builder::new()
                .name(format!("http-{i}"))
                .spawn(move || {
                    while let Ok(req) = server.recv() {
                        handle(&shared, req);
                    }
                })
                .expect("spawning a server thread")
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

struct Shared {
    store: Store,
    token: String,
    /// Built playlists, most recently used last.  Looked up by key, so a
    /// playlist busy with a slow delete holds up no other.
    playlists: Mutex<VecDeque<(PlaylistKey, Arc<Mutex<Playlist>>)>>,
}

/// A failure that maps to one HTTP status.
struct ApiError(u16, String);

fn err<T>(status: u16, msg: impl Into<String>) -> Result<T, ApiError> {
    Err(ApiError(status, msg.into()))
}

type Reply = Response<Box<dyn Read + Send>>;

fn handle(shared: &Shared, mut req: Request) {
    let started = Instant::now();
    let (method, url) = (req.method().clone(), req.url().to_owned());
    let reply = route(shared, &mut req).unwrap_or_else(|ApiError(status, msg)| {
        if status >= 500 {
            log::warn!("{method} {}: {msg}", url.split('?').next().unwrap_or(""));
        }
        json_reply(status, &json!({ "error": msg }))
    });
    log::debug!(
        "{method} {} -> {} in {:.1} ms",
        url.split('?').next().unwrap_or(""),
        reply.status_code().0,
        started.elapsed().as_secs_f64() * 1e3
    );
    let _ =
        req.respond(reply.with_header(header("X-Content-Type-Options", "nosniff")).with_header(header("Referrer-Policy", "no-referrer")));
}

fn route(shared: &Shared, req: &mut Request) -> Result<Reply, ApiError> {
    let url = req.url().to_owned();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let params = Params(query.to_owned());
    match (req.method(), path) {
        (Method::Get, "/") => Ok(page(shared, &params)),
        (Method::Get, FONT_URL) => {
            Ok(bytes_reply(200, FONT.to_vec(), "font/ttf").with_header(header("Cache-Control", "public, max-age=604800")))
        }
        (Method::Get, p) if p.starts_with("/api/") => {
            authorize(shared, req, &params)?;
            match p {
                "/api/recents" => recents(shared),
                "/api/playlist" => playlist_info(shared, &params),
                "/api/item" => item(shared, &params),
                "/api/image" => media(shared, req, &params),
                _ => err(404, "not found"),
            }
        }
        (Method::Post, p) => {
            let body = read_body(req)?;
            authorize(shared, req, &params)?;
            match p {
                "/api/delete" => delete(shared, &body),
                "/api/session" => save_position(shared, &body),
                "/api/restart" => edit_session(shared, &body, Session::restart),
                "/api/remove" => {
                    let (source, sort) = session_key(shared, &body)?;
                    shared.store.edit(|st| st.remove(&source, sort));
                    Ok(json_reply(200, &json!({ "ok": true })))
                }
                _ => err(404, "not found"),
            }
        }
        _ => err(404, "not found"),
    }
}

// --- Pages and auth ----------------------------------------------------------

/// The page itself is public: it holds no data, and a visitor without the
/// token sees a friendly message instead of raw JSON.
fn page(shared: &Shared, params: &Params) -> Reply {
    let config = json!({
        "default_duration": store::DEFAULT_DURATION,
        "max_duration": store::MAX_DURATION,
        "loader_delay_ms": 300,
    });
    let body = PAGE.replacen(CONFIG_SLOT, &CONFIG_SLOT.replace("{}", &config.to_string()), 1);
    let mut r = bytes_reply(200, body.into_bytes(), "text/html; charset=utf-8")
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header(
            "Content-Security-Policy",
            "default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'; font-src 'self'; \
             script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'",
        ));
    if params.get("k").is_some_and(|k| same_token(&k, &shared.token)) {
        r = r.with_header(header("Set-Cookie", &format!("{COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000", shared.token)));
    }
    r
}

fn authorize(shared: &Shared, req: &Request, params: &Params) -> Result<(), ApiError> {
    let mut candidates: Vec<String> = params.get("k").into_iter().collect();
    for h in req.headers() {
        if h.field.equiv("X-Auth-Token") {
            candidates.push(h.value.as_str().to_owned());
        } else if h.field.equiv("Cookie") {
            for part in h.value.as_str().split(';') {
                if let Some((COOKIE, v)) = part.trim().split_once('=') {
                    candidates.push(v.to_owned());
                }
            }
        }
    }
    if candidates.iter().any(|c| same_token(c, &shared.token)) { Ok(()) } else { err(403, FORBIDDEN) }
}

/// Constant-time comparison, so response timing reveals nothing.
fn same_token(candidate: &str, token: &str) -> bool {
    let (a, b) = (candidate.as_bytes(), token.as_bytes());
    !b.is_empty() && a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn valid_token(t: &str) -> bool {
    (1..=128).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
}

/// The stored token, or a new one (saved for next time).
fn token_from(file: &Path) -> String {
    if let Ok(t) = std::fs::read_to_string(file) {
        let t = t.trim();
        if valid_token(t) {
            return t.to_owned();
        }
        if !t.is_empty() {
            eprintln!("Ignoring the token in {}: it may only use A-Z a-z 0-9 - _ . ~", file.display());
        }
    }
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).expect("the system random number generator");
    let token = URL_SAFE_NO_PAD.encode(raw);
    if let Err(e) = write_private(file, &token) {
        eprintln!("Could not save {}: {e}", file.display());
    }
    token
}

fn write_private(file: &Path, token: &str) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, format!("{token}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// The addresses other devices can reach this one on (best effort).
fn lan_addresses() -> Vec<String> {
    // Connecting a UDP socket sends nothing; it picks the outgoing interface.
    let ip = UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect("8.8.8.8:80").and_then(|()| s.local_addr())).map(|a| a.ip());
    match ip {
        Ok(ip @ IpAddr::V4(v4)) if !v4.is_loopback() => vec![ip.to_string()],
        _ => vec!["<this-computer's-address>".into()],
    }
}

// --- Sessions and playlists ---------------------------------------------------

fn encode_id(source: &Path) -> String {
    URL_SAFE_NO_PAD.encode(source.to_string_lossy().as_bytes())
}

fn decode_id(id: &str) -> Result<PathBuf, ApiError> {
    URL_SAFE_NO_PAD
        .decode(id.trim_end_matches('='))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(PathBuf::from)
        .ok_or(ApiError(400, "invalid slideshow id".into()))
}

/// The session a request names by `id` and `sort`.
fn find_session(shared: &Shared, id: Option<&str>, sort: Option<&str>) -> Result<Session, ApiError> {
    let source = decode_id(id.filter(|s| !s.is_empty()).ok_or(ApiError(400, "missing \"id\"".into()))?)?;
    let state = shared.store.load();
    let sort = sort.and_then(Sort::parse);
    let key = crate::collection::path_key(&source.to_string_lossy());
    state
        .recents
        .iter()
        .filter(|s| crate::collection::path_key(&s.source.to_string_lossy()) == key)
        .find(|s| sort.is_none_or(|x| s.sort == x))
        .cloned()
        .ok_or(ApiError(404, "this slideshow is no longer in the recent list".into()))
}

fn session_key(shared: &Shared, body: &Value) -> Result<(PathBuf, Sort), ApiError> {
    let s = find_session(shared, body["id"].as_str(), body["sort"].as_str())?;
    Ok((s.source, s.sort))
}

/// What makes two sessions play the same slides in the same order.
type PlaylistKey = (String, SourceKind, Sort, u64, bool, u8);

fn playlist_key(s: &Session) -> PlaylistKey {
    (crate::collection::path_key(&s.source.to_string_lossy()), s.kind, s.sort, s.seed, s.recursive, s.filter)
}

/// One session's slides in the desktop's order, shared by every request.
struct Playlist {
    source: PathBuf,
    kind: SourceKind,
    sort: Sort,
    seed: u64,
    mask: u8,
    coll: Collection,
    /// The session's saved file when the playlist was built.
    start: Option<u32>,
    /// Stamp of the list file when read (lists), or when scanned (folders).
    stamp: Option<std::time::SystemTime>,
    built: Instant,
    generation: u64,
    deletes: u32,
}

impl Playlist {
    fn version(&self) -> String {
        format!("{:?}-{:x}-{}-{}", self.sort, self.seed, self.generation, self.deletes).to_lowercase()
    }

    fn stale(&self) -> bool {
        match self.kind {
            SourceKind::List => modified(&self.source) != self.stamp,
            SourceKind::Folder => self.built.elapsed() > FOLDER_REFRESH,
        }
    }

    fn total(&self) -> usize {
        self.coll.count(self.mask)
    }

    /// The file at position `i`, checked against the client's version.
    fn at(&self, i: usize, version: Option<&str>) -> Result<u32, ApiError> {
        if version.is_some_and(|v| v != self.version()) {
            return err(409, "the slideshow changed since it was loaded; reload it and try again");
        }
        self.coll.at_rank(i, self.mask).ok_or(ApiError(404, "position out of range".into()))
    }

    /// Where the session resumes: its saved file if still there, else its
    /// saved position.
    fn resume(&self, s: &Session) -> usize {
        let total = self.total();
        let hint = s.last_index.unwrap_or(0).min(total.saturating_sub(1));
        let Some(want) = &s.last_path else { return hint };
        let key = crate::collection::path_key(&want.to_string_lossy());
        let is_want = |id: u32| crate::collection::path_key(&self.coll.path(id).to_string_lossy()) == key;
        // Usually the saved position still holds the file, or the file is
        // the one registered when the playlist was built; searching every
        // position is the rare fallback.
        if self.coll.at_rank(hint, self.mask).is_some_and(is_want) {
            return hint;
        }
        if let Some(k) = self.start.filter(|&id| is_want(id)).and_then(|id| self.coll.rank(id, self.mask)) {
            return k;
        }
        (0..total).find(|&k| self.coll.at_rank(k, self.mask).is_some_and(is_want)).unwrap_or(hint)
    }
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Read a session's source to the end into a collection.
fn build(s: &Session, settings: &store::Settings) -> Result<Playlist, ApiError> {
    let ready = Arc::new((Mutex::new(false), Condvar::new()));
    let signal = ready.clone();
    let wake: crate::media::loader::Wake = Arc::new(move || {
        *signal.0.lock().unwrap() = true;
        signal.1.notify_one();
    });
    let stamp = modified(&s.source);
    if stamp.is_none() {
        return err(404, format!("{} is gone", s.source.display()));
    }
    let mut src = crate::app::source::open(s, settings, wake);
    let coll = &mut src.coll;
    while !coll.done {
        src.inbox.drain(Duration::from_millis(50), |m| coll.apply(m));
        if !coll.done {
            let mut woken = ready.0.lock().unwrap();
            if !*woken {
                woken = ready.1.wait_timeout(woken, Duration::from_millis(50)).unwrap().0;
            }
            *woken = false;
        }
    }
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    Ok(Playlist {
        source: s.source.clone(),
        kind: s.kind,
        sort: s.sort,
        seed: s.seed,
        mask: s.filter,
        start: src.start,
        coll: src.coll,
        stamp,
        built: Instant::now(),
        generation: GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        deletes: 0,
    })
}

/// The session's playlist, built (or rebuilt, when `refresh` and its
/// source changed) as needed.
fn playlist(shared: &Shared, s: &Session, refresh: bool) -> Result<Arc<Mutex<Playlist>>, ApiError> {
    let key = playlist_key(s);
    let cached = {
        let mut cache = shared.playlists.lock().unwrap();
        cache.iter().position(|(k, _)| *k == key).map(|pos| {
            let entry = cache.remove(pos).expect("found above");
            let p = entry.1.clone();
            cache.push_back(entry);
            p
        })
    };
    if let Some(p) = cached
        && !(refresh && p.lock().unwrap().stale())
    {
        return Ok(p);
    }
    // Built outside the cache lock: a big folder takes a while.
    let settings = shared.store.load().settings;
    let p = Arc::new(Mutex::new(build(s, &settings)?));
    let mut cache = shared.playlists.lock().unwrap();
    cache.retain(|(k, _)| *k != key);
    while cache.len() >= MAX_PLAYLISTS {
        cache.pop_front();
    }
    cache.push_back((key, p.clone()));
    Ok(p)
}

// --- API -----------------------------------------------------------------------

fn recents(shared: &Shared) -> Result<Reply, ApiError> {
    let items: Vec<Value> = shared
        .store
        .load()
        .recents
        .iter()
        .map(|s| {
            let exists = s.source.exists();
            let mut details = vec![s.source.to_string_lossy().into_owned()];
            if !exists {
                details.push("Not found - it was moved or deleted".into());
            }
            json!({
                "id": encode_id(&s.source),
                "name": s.name(),
                "sort": format!("{:?}", s.sort).to_lowercase(),
                "meta": s.summary(),
                "details": details,
                "exists": exists,
            })
        })
        .collect();
    Ok(json_reply(200, &json!({ "items": items })))
}

fn playlist_info(shared: &Shared, params: &Params) -> Result<Reply, ApiError> {
    let s = find_session(shared, params.get("id").as_deref(), params.get("sort").as_deref())?;
    let p = playlist(shared, &s, true)?;
    let p = p.lock().unwrap();
    Ok(json_reply(
        200,
        &json!({
            "id": encode_id(&s.source),
            "name": s.name(),
            "path": s.source.to_string_lossy(),
            "sort": format!("{:?}", s.sort).to_lowercase(),
            "seed": s.seed,
            "total": p.total(),
            "index": p.resume(&s),
            "version": p.version(),
            "duration": s.duration,
            "meta": s.summary(),
        }),
    ))
}

fn position(params: &Params) -> Result<usize, ApiError> {
    params.get("i").and_then(|i| i.parse().ok()).ok_or(ApiError(400, "missing or invalid \"i\"".into()))
}

fn item(shared: &Shared, params: &Params) -> Result<Reply, ApiError> {
    let s = find_session(shared, params.get("id").as_deref(), params.get("sort").as_deref())?;
    let i = position(params)?;
    let (path, format) = {
        let p = playlist(shared, &s, false)?;
        let p = p.lock().unwrap();
        let id = p.at(i, params.get("v").as_deref())?;
        (p.coll.path(id), p.coll.format(id))
    };
    // An animation holds its slide for one full loop (the client shows the
    // slide for whichever is longer, this or the slide time).
    let hold = matches!(format, Format::Gif | Format::Webp | Format::Png).then(|| anim::loop_ms(&path, format)).flatten();
    Ok(json_reply(
        200,
        &json!({
            "i": i,
            "name": path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
            "path": path.to_string_lossy(),
            "exists": path.is_file(),
            "hold_ms": hold.unwrap_or(0),
            "kind": if format.is_video() { "video" } else { "image" },
        }),
    ))
}

/// The type browsers render natively, by extension; `None` to convert.
fn native_type(path: &Path, format: Format) -> Option<&'static str> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    Some(match (format, ext.as_str()) {
        (Format::Jpeg, _) => "image/jpeg",
        (Format::Png, _) => "image/png",
        (Format::Gif, _) => "image/gif",
        (Format::Webp, _) => "image/webp",
        (Format::Bmp, _) => "image/bmp",
        (Format::Ico, _) => "image/x-icon",
        (Format::Avif, _) => "image/avif",
        (Format::Svg, _) => "image/svg+xml",
        (Format::Video, "webm") => "video/webm",
        (Format::Video, "mov") => "video/quicktime",
        (Format::Video, "mkv") => "video/x-matroska",
        (Format::Video, "ogv") => "video/ogg",
        (Format::Video, _) => "video/mp4",
        _ => return None,
    })
}

fn media(shared: &Shared, req: &Request, params: &Params) -> Result<Reply, ApiError> {
    let s = find_session(shared, params.get("id").as_deref(), params.get("sort").as_deref())?;
    let i = position(params)?;
    let (path, format) = {
        let p = playlist(shared, &s, false)?;
        let p = p.lock().unwrap();
        let id = p.at(i, None)?;
        (p.coll.path(id), p.coll.format(id))
    };
    let name = || path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let meta = std::fs::metadata(&path).map_err(|_| ApiError(404, format!("file not found: {}", name())))?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let etag = format!("\"{mtime:x}-{:x}\"", meta.len());
    // No max-age: after a delete a position names another file, so the
    // browser must revalidate (cheaply, with the ETag) every time.
    let cache = [
        header("Cache-Control", "private, no-cache"),
        header("ETag", &etag),
        header("Content-Security-Policy", "default-src 'none'; sandbox"),
    ];
    if request_header(req, "If-None-Match").as_deref() == Some(etag.as_str()) {
        return Ok(with_headers(
            Response::new(StatusCode(304), vec![], Box::new(std::io::empty()) as Box<dyn Read + Send>, Some(0), None),
            cache,
        ));
    }
    let Some(ctype) = native_type(&path, format) else {
        let body = convert(&path, format).map_err(|e| ApiError(500, format!("could not convert {}: {e}", name())))?;
        return Ok(with_headers(bytes_reply(200, body.0, body.1), cache));
    };
    let mut file = File::open(&path).map_err(|_| ApiError(404, format!("file not found: {}", name())))?;
    let len = meta.len();
    let range = request_header(req, "Range").and_then(|r| byte_range(&r, len));
    let (status, start, count) = match range {
        Some(Err(())) => {
            return Ok(Response::new(
                StatusCode(416),
                vec![header("Content-Range", &format!("bytes */{len}"))],
                Box::new(std::io::empty()) as Box<dyn Read + Send>,
                Some(0),
                None,
            ));
        }
        Some(Ok((a, b))) => (206, a, b - a + 1),
        None => (200, 0, len),
    };
    file.seek(SeekFrom::Start(start)).map_err(|e| ApiError(500, e.to_string()))?;
    let mut r = Response::new(
        StatusCode(status),
        vec![header("Content-Type", ctype), header("Accept-Ranges", "bytes")],
        Box::new(file.take(count)) as Box<dyn Read + Send>,
        Some(count as usize),
        None,
    );
    if status == 206 {
        r = r.with_header(header("Content-Range", &format!("bytes {start}-{}/{len}", start + count - 1)));
    }
    Ok(with_headers(r, cache))
}

/// One `bytes=a-b` range within `len`: `None` to send everything (no or an
/// unsupported range), `Err` when it lies outside the file.
fn byte_range(value: &str, len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let r = if a.is_empty() {
        // The last b bytes.
        let n: u64 = b.parse().ok()?;
        (n > 0 && len > 0).then(|| (len.saturating_sub(n), len - 1))
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() { len.saturating_sub(1) } else { b.parse::<u64>().ok()?.min(len.saturating_sub(1)) };
        (start < len && start <= end).then_some((start, end))
    };
    Some(r.ok_or(()))
}

/// Decode a picture browsers cannot show and encode it as JPEG (or PNG when
/// it has transparency).
fn convert(path: &Path, format: Format) -> Result<(Vec<u8>, &'static str), String> {
    let px = still::decode(path, format, Some(CONVERT_BOUND)).map_err(|e| e.0)?.pixels;
    let color = match px.channels {
        1 => image::ExtendedColorType::L8,
        3 => image::ExtendedColorType::Rgb8,
        _ => image::ExtendedColorType::Rgba8,
    };
    let mut out = Cursor::new(Vec::new());
    let ctype = if px.channels == 4 {
        image::codecs::png::PngEncoder::new(&mut out).write_image(&px.data, px.width, px.height, color).map_err(|e| e.to_string())?;
        "image/png"
    } else {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90)
            .write_image(&px.data, px.width, px.height, color)
            .map_err(|e| e.to_string())?;
        "image/jpeg"
    };
    Ok((out.into_inner(), ctype))
}

fn delete(shared: &Shared, body: &Value) -> Result<Reply, ApiError> {
    let s = find_session(shared, body["id"].as_str(), body["sort"].as_str())?;
    let i = body["i"].as_u64().ok_or(ApiError(400, "missing or invalid \"i\"".into()))? as usize;
    let p = playlist(shared, &s, false)?;
    let mut p = p.lock().unwrap();
    // The version is required: a missing one never matches, so a delete
    // cannot land on whatever file the position names by now.
    let id = p.at(i, Some(body["v"].as_str().unwrap_or("")))?;
    let path = p.coll.path(id);
    trash::delete(&path).map_err(|e| ApiError(500, format!("could not delete {}: {e}", path.display())))?;
    log::info!("moved to the trash: {}", path.display());
    p.coll.remove(id);
    p.deletes += 1;
    let total = p.total();
    Ok(json_reply(
        200,
        &json!({
            "ok": true,
            "total": total,
            "index": if i < total { i } else { 0 },
            "version": p.version(),
            "path": path.to_string_lossy(),
        }),
    ))
}

/// Checkpoint the web viewer's position (and duration) into the session.
fn save_position(shared: &Shared, body: &Value) -> Result<Reply, ApiError> {
    let s = find_session(shared, body["id"].as_str(), body["sort"].as_str())?;
    let i = body["i"].as_u64().ok_or(ApiError(400, "missing or invalid \"i\"".into()))? as usize;
    let (path, i, total) = {
        let p = playlist(shared, &s, false)?;
        let p = p.lock().unwrap();
        let total = p.total();
        if total == 0 {
            return err(404, "the slideshow is empty");
        }
        let i = i.min(total - 1);
        (p.coll.path(p.at(i, None)?), i, total)
    };
    let duration = body["duration"].as_f64();
    let mut found = false;
    shared.store.edit(|st| {
        if let Some(x) = st.recents.iter_mut().find(|x| x.same_as(&s.source, s.sort)) {
            x.last_path = Some(path);
            x.last_index = Some(i);
            x.total = Some(total);
            x.last_used = store::now();
            if let Some(d) = duration {
                x.duration = store::clamp_duration(d);
            }
            found = true;
        }
    });
    Ok(json_reply(200, &json!({ "ok": found, "index": i, "total": total })))
}

fn edit_session(shared: &Shared, body: &Value, change: fn(&mut Session)) -> Result<Reply, ApiError> {
    let (source, sort) = session_key(shared, body)?;
    shared.store.edit(|st| {
        if let Some(x) = st.recents.iter_mut().find(|x| x.same_as(&source, sort)) {
            change(x);
        }
    });
    Ok(json_reply(200, &json!({ "ok": true })))
}

// --- HTTP helpers ----------------------------------------------------------------

struct Params(String);

impl Params {
    /// A query parameter, percent-decoded.
    fn get(&self, name: &str) -> Option<String> {
        self.0.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| percent_decode(v))
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len()
                && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) =>
            {
                out.push(v);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_body(req: &mut Request) -> Result<Value, ApiError> {
    if req.body_length().is_some_and(|n| n > MAX_BODY) {
        return err(400, "expected a JSON body under 1 MB");
    }
    let mut raw = Vec::new();
    req.as_reader().take(MAX_BODY as u64 + 1).read_to_end(&mut raw).map_err(|e| ApiError(400, e.to_string()))?;
    if raw.len() > MAX_BODY {
        return err(400, "expected a JSON body under 1 MB");
    }
    match serde_json::from_slice::<Value>(&raw) {
        Ok(v @ Value::Object(_)) => Ok(v),
        Ok(_) => err(400, "expected a JSON object"),
        Err(_) => err(400, "invalid JSON body"),
    }
}

fn request_header(req: &Request, name: &'static str) -> Option<String> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_owned())
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("a valid header")
}

fn with_headers(mut r: Reply, headers: impl IntoIterator<Item = Header>) -> Reply {
    for h in headers {
        r.add_header(h);
    }
    r
}

fn bytes_reply(status: u16, body: Vec<u8>, ctype: &str) -> Reply {
    let len = body.len();
    Response::new(
        StatusCode(status),
        vec![header("Content-Type", ctype)],
        Box::new(Cursor::new(body)) as Box<dyn Read + Send>,
        Some(len),
        None,
    )
}

fn json_reply(status: u16, v: &Value) -> Reply {
    bytes_reply(status, v.to_string().into_bytes(), "application/json; charset=utf-8").with_header(header("Cache-Control", "no-store"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(byte_range("bytes=0-99", 1000), Some(Ok((0, 99))));
        assert_eq!(byte_range("bytes=900-", 1000), Some(Ok((900, 999))));
        assert_eq!(byte_range("bytes=-100", 1000), Some(Ok((900, 999))));
        assert_eq!(byte_range("bytes=990-2000", 1000), Some(Ok((990, 999))));
        assert_eq!(byte_range("bytes=1000-", 1000), Some(Err(())));
        assert_eq!(byte_range("bytes=0-1,5-9", 1000), None);
        assert_eq!(byte_range("items=0-1", 1000), None);
    }

    #[test]
    fn tokens_and_ids() {
        assert!(same_token("abc", "abc"));
        assert!(!same_token("abd", "abc"));
        assert!(!same_token("", ""));
        assert!(valid_token("a-Z_0.~"));
        assert!(!valid_token("a b"));
        let p = Path::new("/photos/été 2024");
        assert_eq!(decode_id(&encode_id(p)).ok(), Some(p.to_path_buf()));
        assert!(decode_id("%%%").is_err());
        assert_eq!(percent_decode("a%20b+c%2"), "a b c%2");
    }
}
