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
//!   ...) are converted on the way out, a few at a time.  Videos are served
//!   with byte ranges so the browser can seek.
//! - Each request runs on a thread of its own, so a client that stops
//!   reading (a paused video, a phone that left the network) or a decoder
//!   that panics holds up only that request.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use if_addrs::IfAddr;
use image::ImageEncoder;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::app::ops;
use crate::collection::{Collection, Sort};
use crate::media::anim;
use crate::media::format::{ALL_CATEGORIES, Format};
use crate::media::still;
use crate::store::{self, Session, Settings, SourceKind, Store};

pub const DEFAULT_PORT: u16 = 8765;
const COOKIE: &str = "istk";
const MAX_BODY: usize = 1 << 20;
const MAX_PLAYLISTS: usize = 8;
/// How many of the web view's latest deletes can be undone.
const UNDO_DEPTH: usize = 20;
/// A folder playlist is rescanned when opened again after this long.
const FOLDER_REFRESH: Duration = Duration::from_secs(300);
/// Converted pictures are scaled down to fit this (a phone needs no more).
const CONVERT_BOUND: (u32, u32) = (3840, 3840);
/// At most this many pictures are converted at once: one decode may take up
/// to a gigabyte, and every phone preloads its neighbours.
const CONVERSIONS: usize = 2;
/// The most a byte range is answered with.  The browser asks for the rest as
/// it plays, so a video it stops reading (paused, or the phone gone) leaves
/// little unsent, and no response lasts the whole video.
const MAX_RANGE: u64 = 8 << 20;
/// Files the page loads, public like the page itself: (path, body, type).
const FILES: [(&str, &[u8], &str); 3] = [
    ("/fonts/NotoSans-Regular.ttf", include_bytes!("../fonts/Noto_Sans/NotoSans-Regular.ttf"), "font/ttf"),
    // A tiny silent video, played to keep a phone's screen on (see
    // keepAwake in the page).
    ("/keepawake.mp4", include_bytes!("../assets/keepawake.mp4"), "video/mp4"),
    ("/keepawake.webm", include_bytes!("../assets/keepawake.webm"), "video/webm"),
];
const FORBIDDEN: &str = "forbidden - open the full URL printed by the server (it contains your token)";

/// The page, with its settings filled in: the limits it shares with the
/// desktop, and what this computer's trash is called and can do.
static PAGE: LazyLock<String> = LazyLock::new(|| {
    let slot = r#"<script id="config" type="application/json">{}</script>"#;
    let config = json!({
        "default_duration": store::DEFAULT_DURATION,
        "max_duration": store::MAX_DURATION,
        "loader_delay_ms": 300,
        "can_undo": ops::CAN_RESTORE,
        "trash": if cfg!(windows) { "Recycle Bin" } else { "trash" },
    });
    include_str!("../assets/web_ui.html").replacen(slot, &slot.replace("{}", &config.to_string()), 1)
});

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
    let links = links(&opts.host, opts.port, &token);
    println!("Instant Slideshow - web view");
    println!("Sessions from: {}\n", store.path().display());
    if links.len() > 1 {
        println!("Open on your phone, with the address of the network it is on:");
    } else {
        println!("Open on your phone (same network):");
    }
    for link in links {
        println!("  {link}");
    }
    println!("\nToken: {token} ({origin})\nPress Ctrl+C to stop.");

    let shared = Arc::new(Shared { store, token, playlists: Mutex::new(VecDeque::new()), deleted: Mutex::new(VecDeque::new()) });
    // tiny_http already runs a thread per connection, so this at most
    // doubles them.  A panic ends only its own request, which tiny_http then
    // answers with a 500.
    loop {
        let req = server.recv().map_err(|e| format!("The server stopped: {e}"))?;
        let shared = shared.clone();
        if let Err(e) = std::thread::Builder::new().name("http".into()).spawn(move || handle(&shared, req)) {
            log::error!("could not start a thread for a request: {e}");
        }
    }
}

struct Shared {
    store: Store,
    token: String,
    /// Playlists, most recently used last.  Each sits in a slot of its own,
    /// so a slow build or delete holds up only requests for that playlist,
    /// and those wait for its one build instead of each scanning.
    playlists: Mutex<VecDeque<(PlaylistKey, Slot)>>,
    /// The latest deletes, oldest first, for undo.
    deleted: Mutex<VecDeque<Deleted>>,
}

type Slot = Arc<Mutex<Option<Playlist>>>;

/// A file the web view moved to the trash.
struct Deleted {
    /// What the page sends back to undo it.
    undo: u64,
    key: PlaylistKey,
    id: u32,
    path: PathBuf,
    generation: u64,
}

/// A failure that maps to one HTTP status.
struct ApiError(u16, String);

fn api(status: u16, msg: impl Into<String>) -> ApiError {
    ApiError(status, msg.into())
}

type Reply = Response<Box<dyn Read + Send>>;

fn handle(shared: &Shared, mut req: Request) {
    let started = Instant::now();
    let method = req.method().clone();
    let url = req.url().to_owned();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let reply = route(shared, &mut req, path, &Args::from_query(query)).unwrap_or_else(|ApiError(status, msg)| {
        if status >= 500 {
            log::warn!("{method} {path}: {msg}");
        }
        json_reply(status, &json!({ "error": msg }))
    });
    log::debug!("{method} {path} -> {} in {:.1} ms", reply.status_code().0, started.elapsed().as_secs_f64() * 1e3);
    let _ =
        req.respond(reply.with_header(header("X-Content-Type-Options", "nosniff")).with_header(header("Referrer-Policy", "no-referrer")));
}

fn route(shared: &Shared, req: &mut Request, path: &str, query: &Args) -> Result<Reply, ApiError> {
    match (req.method(), path) {
        (Method::Get, "/") => Ok(page(shared, query)),
        (Method::Get, p) if p.starts_with("/api/") => {
            authorize(shared, req, query)?;
            match p {
                "/api/recents" => recents(shared),
                "/api/playlist" => playlist_info(shared, query),
                "/api/item" => item(shared, query),
                "/api/image" => media(shared, req, query),
                _ => Err(api(404, "not found")),
            }
        }
        (Method::Get, p) => {
            let &(_, body, ctype) = FILES.iter().find(|f| f.0 == p).ok_or_else(|| api(404, "not found"))?;
            // Ranges too: Safari plays no video from a server without them.
            Ok(ranged(req, Cursor::new(body), body.len() as u64, ctype)?.with_header(header("Cache-Control", "public, max-age=604800")))
        }
        (Method::Post, p) => {
            // Before the body: a stranger is not read from.
            same_site_post(req)?;
            authorize(shared, req, query)?;
            let body = read_body(req)?;
            match p {
                "/api/delete" => delete(shared, &body),
                "/api/undo-delete" => undo_delete(shared, &body),
                "/api/session" => save_position(shared, &body),
                "/api/restart" | "/api/remove" => {
                    let (s, _) = session(shared, &body)?;
                    let restart = p == "/api/restart";
                    shared.store.edit(|st| {
                        if restart {
                            st.touch(&s.source, s.sort).map(Session::restart);
                        } else {
                            st.remove(&s.source, s.sort);
                        }
                    });
                    Ok(json_reply(200, &json!({ "ok": true })))
                }
                _ => Err(api(404, "not found")),
            }
        }
        _ => Err(api(404, "not found")),
    }
}

/// A request's arguments: the query string's for GET, the JSON body's for
/// POST.
struct Args(serde_json::Map<String, Value>);

impl Args {
    fn from_query(query: &str) -> Args {
        Args(form_urlencoded::parse(query.as_bytes()).map(|(k, v)| (k.into_owned(), Value::String(v.into_owned()))).collect())
    }

    fn str(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.as_str()
    }

    /// The slide position `i`, a number in a body or text in a query.
    fn index(&self) -> Result<usize, ApiError> {
        let i = match self.0.get("i") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.parse().ok(),
            _ => None,
        };
        i.and_then(|i| usize::try_from(i).ok()).ok_or_else(|| api(400, "missing or invalid \"i\""))
    }
}

// --- Page and auth -------------------------------------------------------------

/// The page itself is public: it holds no data, and a visitor without the
/// token sees a friendly message instead of raw JSON.
fn page(shared: &Shared, query: &Args) -> Reply {
    let mut r =
        static_reply(PAGE.as_bytes(), "text/html; charset=utf-8").with_header(header("Cache-Control", "no-store")).with_header(header(
            "Content-Security-Policy",
            "default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'; font-src 'self'; \
             script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'",
        ));
    if query.str("k").is_some_and(|k| same_token(k, &shared.token)) {
        r = r.with_header(header("Set-Cookie", &format!("{COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000", shared.token)));
    }
    r
}

fn authorize(shared: &Shared, req: &Request, query: &Args) -> Result<(), ApiError> {
    let mut candidates: Vec<&str> = query.str("k").into_iter().collect();
    for h in req.headers() {
        if h.field.equiv("X-Auth-Token") {
            candidates.push(h.value.as_str());
        } else if h.field.equiv("Cookie") {
            candidates.extend(h.value.as_str().split(';').filter_map(|part| part.trim().strip_prefix(COOKIE)?.strip_prefix('=')));
        }
    }
    if candidates.iter().any(|c| same_token(c, &shared.token)) { Ok(()) } else { Err(api(403, FORBIDDEN)) }
}

/// Refuse a POST that another site's page could have sent with this
/// browser's cookie.  Pages served from other ports of this computer count
/// as the same site, so the cookie's SameSite does not stop them.  Requiring
/// a JSON body does: a page cannot send one to another origin without a
/// preflight, which this server never approves.
fn same_site_post(req: &Request) -> Result<(), ApiError> {
    let host = request_header(req, "Host").unwrap_or_default();
    if foreign(request_header(req, "Origin").as_deref(), &host, request_header(req, "Sec-Fetch-Site").as_deref()) {
        return Err(api(403, "requests from other sites are refused"));
    }
    let json = request_header(req, "Content-Type").is_some_and(|t| t.trim_start().to_ascii_lowercase().starts_with("application/json"));
    if json { Ok(()) } else { Err(api(415, "expected a JSON body (Content-Type: application/json)")) }
}

/// Whether the browser says a request came from a page of another origin
/// than `host`.  Tools that send neither header are not browsers.
fn foreign(origin: Option<&str>, host: &str, fetch_site: Option<&str>) -> bool {
    let other_origin = origin.is_some_and(|o| !o.split_once("://").is_some_and(|(_, rest)| rest.eq_ignore_ascii_case(host)));
    other_origin || fetch_site.is_some_and(|s| s != "same-origin" && s != "none")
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

/// The links to print: one per address other devices may reach this one on,
/// each with its network's name when there are several.
fn links(host: &str, port: u16, token: &str) -> Vec<String> {
    let link = |host: &str| format!("http://{host}:{port}/?k={token}");
    if host != "0.0.0.0" && host != "::" {
        return vec![link(host)];
    }
    let hosts = by_reach(lan_hosts(), default_route());
    match hosts.as_slice() {
        [] => vec![link("<this-computer's-address>")],
        [(ip, _)] => vec![link(&ip.to_string())],
        _ => {
            let width = hosts.iter().map(|(ip, _)| link(&ip.to_string()).len()).max().unwrap_or(0);
            hosts.iter().map(|(ip, name)| format!("{:width$}   ({name})", link(&ip.to_string()))).collect()
        }
    }
}

/// This computer's IPv4 addresses on networks that are up, with the names
/// of their adapters.
fn lan_hosts() -> Vec<(Ipv4Addr, String)> {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    all.into_iter()
        .filter_map(|i| match i.addr {
            // Point-to-point links are VPN tunnels and the like, which a
            // phone on the same Wi-Fi cannot reach.
            IfAddr::V4(ref a) if i.is_oper_up() && !i.is_p2p() && !a.ip.is_loopback() && !a.ip.is_link_local() => Some((a.ip, i.name)),
            _ => None,
        })
        .collect()
}

/// The address of the network the default route uses.  Connecting a UDP
/// socket sends nothing; it only picks the interface.
fn default_route() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

/// The likeliest to work first: the default route's network (usually the
/// Wi-Fi or Ethernet, unless a VPN holds it), then private networks.
fn by_reach(mut hosts: Vec<(Ipv4Addr, String)>, default: Option<Ipv4Addr>) -> Vec<(Ipv4Addr, String)> {
    hosts.sort_by_key(|(ip, _)| (Some(*ip) != default, !ip.is_private()));
    hosts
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
        .ok_or_else(|| api(400, "invalid slideshow id"))
}

/// The session a request names by `id` and `sort`, and the settings.  A
/// session no longer listed is 410 Gone, which the page tells apart from a
/// missing file.
fn session(shared: &Shared, args: &Args) -> Result<(Session, Settings), ApiError> {
    let id = args.str("id").filter(|s| !s.is_empty()).ok_or_else(|| api(400, "missing \"id\""))?;
    let source = decode_id(id)?;
    let state = shared.store.load();
    let s = state.find_any(&source, args.str("sort").and_then(Sort::parse)).cloned();
    Ok((s.ok_or_else(|| api(410, "this slideshow is no longer in the recent list"))?, state.settings))
}

/// What makes two sessions play the same slides in the same order.
type PlaylistKey = (String, SourceKind, Sort, u64, bool, u8);

fn playlist_key(s: &Session) -> PlaylistKey {
    (crate::collection::path_key(&s.source.to_string_lossy()), s.kind, s.sort, s.seed, s.recursive, s.mask())
}

/// One session's slides in the desktop's order, shared by every request.
struct Playlist {
    source: PathBuf,
    kind: SourceKind,
    mask: u8,
    coll: Collection,
    /// The session's saved file when the playlist was built.
    start: Option<u32>,
    /// Stamp of the list file when read (lists), or when scanned (folders).
    stamp: Option<SystemTime>,
    built: Instant,
    /// Random, unique to this build: with `changes`, the playlist's version,
    /// which another site therefore cannot guess.
    generation: u64,
    /// Deletes and undos since the build.
    changes: u32,
    /// Animations' loop lengths, read once.
    holds: HashMap<u32, u64>,
    /// A rescan is under way (see `with_playlist`).
    rebuilding: bool,
}

/// One position of a playlist, looked up.
struct Slide {
    id: u32,
    path: PathBuf,
    format: Format,
    generation: u64,
}

impl Playlist {
    fn version(&self) -> String {
        format!("{:x}-{}", self.generation, self.changes)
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
    fn at(&self, i: usize, version: Option<&str>) -> Result<Slide, ApiError> {
        if version.is_some_and(|v| v != self.version()) {
            return Err(api(409, "the slideshow changed since it was loaded; reload it and try again"));
        }
        let id = self.coll.at_rank(i, self.mask).ok_or_else(|| api(404, "position out of range"))?;
        Ok(Slide { id, path: self.coll.path(id), format: self.coll.format(id), generation: self.generation })
    }

    /// Where the session resumes: its saved file if still there, else its
    /// saved position.
    fn resume(&self, s: &Session) -> usize {
        let total = self.total();
        let hint = s.last_index.unwrap_or(0).min(total.saturating_sub(1));
        let Some(want) = s.last_path.as_ref().filter(|p| p.is_file()) else { return hint };
        let key = crate::collection::path_key(&want.to_string_lossy());
        let name = crate::collection::path_key(&want.file_name().unwrap_or_default().to_string_lossy());
        // The name first: it needs no allocation (outside Windows).
        let is_want = |id: u32| {
            let n = self.coll.name(id);
            (if cfg!(windows) { n.to_lowercase() == name } else { n == name })
                && crate::collection::path_key(&self.coll.path(id).to_string_lossy()) == key
        };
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

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Read a session's source to the end into a collection.
fn build(s: &Session, settings: &Settings) -> Result<Playlist, ApiError> {
    let stamp = modified(&s.source).ok_or_else(|| {
        api(404, format!("{} cannot be found: it was moved or deleted, or its drive is not connected", s.source.display()))
    })?;
    let mut src = crate::app::source::open(s, settings, Arc::new(|| {}));
    let coll = &mut src.coll;
    src.inbox.drain_to_end(|m| coll.apply(m));
    // A filter needs GIF, WebP and PNG files filed by what they are.
    if s.mask() != ALL_CATEGORIES {
        coll.check_categories_now();
    }
    Ok(Playlist {
        source: s.source.clone(),
        kind: s.kind,
        mask: s.mask(),
        start: src.start,
        coll: src.coll,
        stamp: Some(stamp),
        built: Instant::now(),
        generation: getrandom::u64().expect("the system random number generator"),
        changes: 0,
        holds: HashMap::new(),
        rebuilding: false,
    })
}

/// Run `f` on the session's playlist, built first if need be.  With
/// `refresh`, one whose source may have changed is rescanned in the
/// background: a big folder takes a while, and until the new playlist is
/// swapped in the old one serves.  The new version then makes clients
/// reload, staying on the file they show.
fn with_playlist<T>(
    shared: &Shared,
    s: &Session,
    settings: &Settings,
    refresh: bool,
    f: impl FnOnce(&mut Playlist) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    let key = playlist_key(s);
    let slot = {
        let mut cache = lock(&shared.playlists);
        let entry = match cache.iter().position(|(k, _)| *k == key) {
            Some(pos) => cache.remove(pos).expect("found above"),
            None => (key, Slot::default()),
        };
        let slot = entry.1.clone();
        cache.push_back(entry);
        if cache.len() > MAX_PLAYLISTS {
            cache.pop_front();
        }
        slot
    };
    let mut p = lock_slot(&slot);
    match p.as_mut() {
        None => *p = Some(build(s, settings)?),
        Some(old) if refresh && !old.rebuilding && old.stale() => {
            old.rebuilding = true;
            let (slot, s, settings) = (slot.clone(), s.clone(), settings.clone());
            std::thread::spawn(move || {
                let fresh = build(&s, &settings);
                // A failed scan (the source is gone) drops the playlist, so
                // the next request builds it again and reports why.
                *lock_slot(&slot) = fresh.ok();
            });
        }
        Some(_) => {}
    }
    f(p.as_mut().expect("built above"))
}

/// A playlist's slot, locked.  A request that panicked while holding it may
/// have left the playlist half changed, so it is dropped and built again.
fn lock_slot(slot: &Slot) -> MutexGuard<'_, Option<Playlist>> {
    slot.lock().unwrap_or_else(|poisoned| {
        slot.clear_poison();
        let mut p = poisoned.into_inner();
        *p = None;
        p
    })
}

/// Lock a mutex whose data a panic cannot leave half changed.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Slide `i` of the session the request names.
fn slide(shared: &Shared, args: &Args, version: Option<&str>) -> Result<(Session, Settings, Slide), ApiError> {
    let (s, settings) = session(shared, args)?;
    let i = args.index()?;
    let slide = with_playlist(shared, &s, &settings, false, |p| p.at(i, version))?;
    Ok((s, settings, slide))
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
                "sort": s.sort,
                "meta": s.summary(),
                "kind": s.kind,
                "details": details,
                "exists": exists,
            })
        })
        .collect();
    Ok(json_reply(200, &json!({ "items": items })))
}

fn playlist_info(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
    let (s, settings) = session(shared, args)?;
    // A reload after the mapping changed names the slide on screen (`i`, and
    // its file as `at`), so it stays on that file rather than its position.
    let anchor = if args.0.contains_key("i") {
        Session { last_path: args.str("at").map(PathBuf::from), last_index: Some(args.index()?), ..s.clone() }
    } else {
        s.clone()
    };
    let (total, index, version) = with_playlist(shared, &s, &settings, true, |p| Ok((p.total(), p.resume(&anchor), p.version())))?;
    Ok(json_reply(
        200,
        &json!({
            "id": encode_id(&s.source),
            "name": s.name(),
            "path": s.source.to_string_lossy(),
            "sort": s.sort,
            "seed": s.seed,
            "total": total,
            "index": index,
            "version": version,
            "duration": s.duration,
            "meta": s.summary(),
        }),
    ))
}

fn item(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
    let (s, settings, sl) = slide(shared, args, args.str("v"))?;
    // An animation holds its slide for one full loop (the client shows the
    // slide for whichever is longer, this or the slide time).  Read once,
    // outside the playlist's lock: a GIF is read to its end.
    let cached = with_playlist(shared, &s, &settings, false, |p| Ok(p.holds.get(&sl.id).copied()))?;
    let hold = cached.unwrap_or_else(|| {
        // A decoder bug must cost the loop length, not the request.
        let ms = std::panic::catch_unwind(|| anim::loop_ms(&sl.path, sl.format)).ok().flatten().unwrap_or(0);
        let _ = with_playlist(shared, &s, &settings, false, |p| Ok(p.holds.insert(sl.id, ms)));
        ms
    });
    Ok(json_reply(
        200,
        &json!({
            "i": args.index()?,
            "name": sl.path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
            "path": sl.path.to_string_lossy(),
            "exists": sl.path.is_file(),
            "hold_ms": hold,
            "kind": if sl.format.is_video() { "video" } else { "image" },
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

fn media(shared: &Shared, req: &Request, args: &Args) -> Result<Reply, ApiError> {
    let (_, _, Slide { path, format, .. }) = slide(shared, args, args.str("v"))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let file = File::open(&path).map_err(|_| api(404, format!("file not found: {name}")))?;
    let meta = file.metadata().map_err(|e| api(500, e.to_string()))?;
    let len = meta.len();
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let etag = format!("\"{mtime:x}-{len:x}\"");
    // No max-age: after a delete a position names another file, so the
    // browser must revalidate (cheaply, with the ETag) every time.
    let cache = [
        header("Cache-Control", "private, no-cache"),
        header("ETag", &etag),
        header("Content-Security-Policy", "default-src 'none'; sandbox"),
    ];
    if request_header(req, "If-None-Match").as_deref() == Some(etag.as_str()) {
        return Ok(with_headers(empty_reply(304), cache));
    }
    let r = match native_type(&path, format) {
        Some(ctype) => ranged(req, file, len, ctype)?,
        None => {
            let (body, ctype) = convert(&path, format).map_err(|e| api(500, format!("could not convert {name}: {e}")))?;
            bytes_reply(200, body, ctype)
        }
    };
    Ok(with_headers(r, cache))
}

/// `body`, or the part of it the request's `Range` asks for.
fn ranged(req: &Request, mut body: impl Read + Seek + Send + 'static, len: u64, ctype: &str) -> Result<Reply, ApiError> {
    let accept = header("Accept-Ranges", "bytes");
    let (start, end) = match request_header(req, "Range").and_then(|r| byte_range(&r, len)) {
        None => return Ok(reply(200, body, len as usize, Some(ctype)).with_header(accept)),
        Some(Err(())) => return Ok(empty_reply(416).with_header(header("Content-Range", &format!("bytes */{len}")))),
        Some(Ok(range)) => range,
    };
    body.seek(SeekFrom::Start(start)).map_err(|e| api(500, e.to_string()))?;
    let count = end - start + 1;
    Ok(reply(206, body.take(count), count as usize, Some(ctype))
        .with_header(accept)
        .with_header(header("Content-Range", &format!("bytes {start}-{end}/{len}"))))
}

/// One `bytes=a-b` range within `len`, cut to `MAX_RANGE`: `None` to send
/// everything (no or an unsupported range), `Err` when it lies outside the
/// file.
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
    Some(r.map(|(a, b)| (a, b.min(a + MAX_RANGE - 1))).ok_or(()))
}

/// Decode a picture browsers cannot show and encode it as JPEG (or PNG when
/// it has transparency).
fn convert(path: &Path, format: Format) -> Result<(Vec<u8>, &'static str), String> {
    let _turn = Turn::take();
    // A decoder bug must cost one picture, as in the window.
    let px = std::panic::catch_unwind(|| still::decode(path, format, Some(CONVERT_BOUND)))
        .map_err(|_| "the decoder crashed on this file".to_owned())?
        .map_err(|e| e.0)?
        .pixels;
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

/// A turn at converting a picture; at most `CONVERSIONS` are out at once.
struct Turn;

static TURNS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

impl Turn {
    fn take() -> Turn {
        let (out, returned) = &TURNS;
        let mut n = returned.wait_while(lock(out), |n| *n >= CONVERSIONS).unwrap_or_else(PoisonError::into_inner);
        *n += 1;
        Turn
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let (out, returned) = &TURNS;
        *lock(out) -= 1;
        returned.notify_one();
    }
}

fn delete(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
    // The version is required: a missing one never matches, so a delete
    // cannot land on whatever file the position names by now.
    let (s, settings, sl) = slide(shared, args, Some(args.str("v").unwrap_or("")))?;
    // Trashed outside the playlist's lock: the Recycle Bin can be slow.
    trash::delete(&sl.path).map_err(|e| api(500, format!("could not delete {}: {e}", sl.path.display())))?;
    log::info!("moved to the trash: {}", sl.path.display());
    let undo = {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let undo = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut deleted = lock(&shared.deleted);
        deleted.push_back(Deleted { undo, key: playlist_key(&s), id: sl.id, path: sl.path.clone(), generation: sl.generation });
        if deleted.len() > UNDO_DEPTH {
            deleted.pop_front();
        }
        undo
    };
    let i = args.index()?;
    with_playlist(shared, &s, &settings, false, |p| {
        // A playlist rebuilt meanwhile no longer lists the file.
        if p.generation == sl.generation && p.coll.remove(sl.id) {
            p.changes += 1;
        }
        let total = p.total();
        Ok(json_reply(
            200,
            &json!({
                "ok": true,
                "total": total,
                "index": if i < total { i } else { 0 },
                "version": p.version(),
                "path": sl.path.to_string_lossy(),
                "undo": undo,
            }),
        ))
    })
}

/// Bring back a file this server deleted, as the window's Ctrl+Z does.
/// Only the latest deletes, each once, and into the session it left.
fn undo_delete(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
    let (s, settings) = session(shared, args)?;
    let undo = args.0.get("undo").and_then(Value::as_u64).ok_or_else(|| api(400, "missing or invalid \"undo\""))?;
    let d = {
        let mut deleted = lock(&shared.deleted);
        let key = playlist_key(&s);
        let pos =
            deleted.iter().position(|d| d.undo == undo && d.key == key).ok_or_else(|| api(404, "that delete can no longer be undone"))?;
        deleted.remove(pos).expect("found above")
    };
    // Outside any lock: the Recycle Bin can be slow.
    ops::restore(&d.path).map_err(|e| api(500, format!("could not restore {}: {e}", d.path.display())))?;
    log::info!("restored from the trash: {}", d.path.display());
    with_playlist(shared, &s, &settings, false, |p| {
        // Ids name files only within one build: a playlist rebuilt
        // meanwhile finds the file at its next rescan.
        let index = (p.generation == d.generation).then(|| {
            p.coll.restore(d.id);
            p.changes += 1;
            p.coll.rank(d.id, p.mask)
        });
        Ok(json_reply(200, &json!({ "ok": true, "total": p.total(), "index": index.flatten(), "version": p.version() })))
    })
}

/// Checkpoint the web viewer's position (and duration) into the session.
fn save_position(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
    let (s, settings) = session(shared, args)?;
    let i = args.index()?;
    let (path, i, total) = with_playlist(shared, &s, &settings, false, |p| {
        let total = p.total();
        if total == 0 {
            return Err(api(404, "the slideshow is empty"));
        }
        let i = i.min(total - 1);
        Ok((p.at(i, None)?.path, i, total))
    })?;
    let duration = args.0.get("duration").and_then(Value::as_f64);
    let mut found = false;
    shared.store.edit(|st| {
        // Watching makes it the most recent, as in the window: Continue and
        // --last resume the slideshow watched last, wherever that was.
        if let Some(x) = st.touch(&s.source, s.sort) {
            x.last_path = Some(path);
            x.last_index = Some(i);
            x.total = Some(total);
            if let Some(d) = duration {
                x.duration = store::clamp_duration(d);
            }
            found = true;
        }
    });
    Ok(json_reply(200, &json!({ "ok": found, "index": i, "total": total })))
}

// --- HTTP helpers ----------------------------------------------------------------

fn read_body(req: &mut Request) -> Result<Args, ApiError> {
    let too_big = || api(400, "expected a JSON body under 1 MB");
    if req.body_length().is_some_and(|n| n > MAX_BODY) {
        return Err(too_big());
    }
    let mut raw = Vec::new();
    req.as_reader().take(MAX_BODY as u64 + 1).read_to_end(&mut raw).map_err(|e| api(400, e.to_string()))?;
    if raw.len() > MAX_BODY {
        return Err(too_big());
    }
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(map)) => Ok(Args(map)),
        Ok(_) => Err(api(400, "expected a JSON object")),
        Err(_) => Err(api(400, "invalid JSON body")),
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

/// A reply of `len` bytes.  The length is always sent as Content-Length:
/// tiny_http would send anything over 32 KB chunked, which hides download
/// sizes and which strict media players may not accept for a range.
fn reply(status: u16, body: impl Read + Send + 'static, len: usize, ctype: Option<&str>) -> Reply {
    let headers = ctype.map(|c| header("Content-Type", c)).into_iter().collect();
    Response::new(StatusCode(status), headers, Box::new(body) as Box<dyn Read + Send>, Some(len), None).with_chunked_threshold(usize::MAX)
}

fn empty_reply(status: u16) -> Reply {
    reply(status, std::io::empty(), 0, None)
}

fn static_reply(body: &'static [u8], ctype: &str) -> Reply {
    reply(200, body, body.len(), Some(ctype))
}

fn bytes_reply(status: u16, body: Vec<u8>, ctype: &str) -> Reply {
    let len = body.len();
    reply(status, Cursor::new(body), len, Some(ctype))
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
        // Long ranges are cut, open-ended ones too: the player asks again.
        let big = 3 * MAX_RANGE;
        assert_eq!(byte_range("bytes=0-", big), Some(Ok((0, MAX_RANGE - 1))));
        assert_eq!(byte_range("bytes=5-", big), Some(Ok((5, MAX_RANGE + 4))));
        assert_eq!(byte_range(&format!("bytes=-{big}"), big), Some(Ok((0, MAX_RANGE - 1))));
    }

    #[test]
    fn conversions_take_turns() {
        use std::sync::atomic::AtomicUsize;
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        let threads: Vec<_> = (0..6)
            .map(|_| {
                std::thread::spawn(|| {
                    let _turn = Turn::take();
                    MOST.fetch_max(NOW.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    NOW.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert!(MOST.load(Ordering::SeqCst) <= CONVERSIONS);
    }

    #[test]
    fn other_sites_are_told_apart() {
        let host = "192.168.1.20:8765";
        assert!(!foreign(None, host, None));
        assert!(!foreign(Some("http://192.168.1.20:8765"), host, Some("same-origin")));
        assert!(!foreign(Some("HTTP://192.168.1.20:8765"), host, None));
        assert!(foreign(Some("http://192.168.1.20:3000"), host, None));
        assert!(foreign(Some("null"), host, None));
        assert!(foreign(None, host, Some("same-site")));
        assert!(foreign(None, host, Some("cross-site")));
    }

    #[test]
    fn likeliest_address_first() {
        let host = |s: &str, name: &str| (s.parse::<Ipv4Addr>().unwrap(), name.to_owned());
        let found = vec![host("8.8.4.4", "public"), host("10.8.0.2", "vpn"), host("192.168.1.20", "wifi")];
        let names = |v: Vec<(Ipv4Addr, String)>| v.into_iter().map(|(_, n)| n).collect::<Vec<_>>();
        assert_eq!(names(by_reach(found.clone(), Some("192.168.1.20".parse().unwrap()))), ["wifi", "vpn", "public"]);
        assert_eq!(names(by_reach(found, None)), ["vpn", "wifi", "public"]);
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
        let q = Args::from_query("id=a%20b+c&i=7");
        assert_eq!(q.str("id"), Some("a b c"));
        assert_eq!(q.index().ok(), Some(7));
    }
}
