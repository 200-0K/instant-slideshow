//! LAN web view: browse and play the desktop's slideshows from a phone or
//! tablet on the same network.  `--serve` runs it by itself, and the
//! window's "Play on phone" inside the app (`PhoneView`).
//!
//! - Every data request needs the secret token (from `?k=`, the
//!   `X-Auth-Token` header, or the cookie the page sets).  It is generated
//!   once and kept in `web_token.txt` next to the settings, so a bookmark
//!   keeps working across restarts.
//! - Slides are addressed as "session + position", and their pictures and
//!   videos as "session + build + file id": the server resolves the file from
//!   its own playlist, so a URL can never name an arbitrary file.
//! - A playlist is built by the same collection code as the desktop, so the
//!   order and the saved positions agree.  Its `version` changes whenever
//!   position → file does; requests that carry a stale version are refused
//!   (409) instead of acting on whatever file the position names now.  A
//!   file id keeps naming its file until the playlist is built again, so a
//!   delete elsewhere does not cut off a video that is playing.
//! - Formats browsers cannot show (TIFF, PCX, TGA, QOI, JPEG XL, camera raw,
//!   ...) are converted on the way out, a few at a time.  Videos are served
//!   with byte ranges so the browser can seek.
//! - Each request runs on a thread of its own, so a client that stops
//!   reading (a paused video, a phone that left the network) or a decoder
//!   that panics holds up only that request.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::net::IpAddr;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use image::ImageEncoder;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use xxhash_rust::xxh3::Xxh3Default;

use crate::app::ops;
use crate::collection::{Collection, Sort};
use crate::drives;
use crate::media::anim;
use crate::media::format::Format;
use crate::media::pdf;
use crate::media::still::{self, Go};
use crate::media::turn::BigTurn;
use crate::roots::Roots;
use crate::store::{self, Session, Settings, SourceKind, Store};

mod banner;

pub const DEFAULT_PORT: u16 = 8765;
/// The window tries this many ports from there: a `--serve` may have the
/// first.
const PORTS: u16 = 10;
const COOKIE: &str = "istk";
const MAX_BODY: usize = 1 << 20;
const MAX_PLAYLISTS: usize = 8;
/// How many of the web view's latest deletes can be undone.
const UNDO_DEPTH: usize = 20;
/// A folder playlist is rescanned when opened again after this long.
const FOLDER_REFRESH: Duration = Duration::from_secs(300);
/// How many of the files a playlist took out as gone it looks for again.
const FORGOTTEN: usize = 32;
/// How many slides after the one on screen a position save makes sure are
/// still there: more than a page shows before its next save, which goes out
/// at least every few seconds while the slides move on (every five slides at
/// half a second).
const AHEAD: usize = 8;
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
/// The answer to every data request while the window has the phone view off.
/// The page knows its status, 423, and goes on once it is on again.
const TURNED_OFF: &str = "The phone view is off. In Instant Slideshow on the computer, press \"Play on phone\".";
const FORBIDDEN: &str = "this link does not work (any more) - scan the code on the PC again, or open the whole link";
const NO_DELETES: &str = "deleting from phones is turned off on the PC";
/// The answer to a request made against an older playlist (409).
const CHANGED: &str = "the slideshow changed since it was loaded; reload it and try again";
/// The answer for a big picture whose page has moved on before its turn
/// came (503).
const SUPERSEDED: &str = "not converted: newer pictures were asked for meanwhile";
/// What this computer's trash is called.
const TRASH: &str = if cfg!(windows) { "Recycle Bin" } else { "trash" };

/// Where the page's settings go.
const CONFIG_SLOT: &str = r#"<script id="config" type="application/json">{}</script>"#;

/// The page, with its settings filled in: the limits and slide-time steps
/// it shares with the desktop, and what this computer's trash is called and
/// can do.
static PAGE: LazyLock<String> = LazyLock::new(|| {
    let config = json!({
        "default_duration": store::DEFAULT_DURATION,
        "max_duration": store::MAX_DURATION,
        "duration_stops": store::DURATION_STOPS,
        "loader_delay_ms": 300,
        "can_undo": ops::CAN_RESTORE,
        "undo_depth": UNDO_DEPTH,
        "trash": TRASH,
    });
    include_str!("../assets/web_ui.html").replacen(CONFIG_SLOT, &CONFIG_SLOT.replace("{}", &config.to_string()), 1)
});

pub struct Options {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
}

/// Serve until the process is stopped.
pub fn run(store: Store, opts: Options) -> Result<(), String> {
    let (token, token_file) = match opts.token {
        Some(t) if valid_token(&t) => (t, None),
        Some(_) => return Err("--token may only use the characters A-Z a-z 0-9 - _ . ~".into()),
        None => (token_from(&key_file(&store)), Some(key_file(&store))),
    };
    let server = Server::http((opts.host.as_str(), opts.port))
        .map_err(|e| format!("Could not listen on {}:{}: {e} (is another copy already serving?)", opts.host, opts.port))?;
    banner::print(&banner::Facts {
        host: &opts.host,
        port: opts.port,
        token: &token,
        state: store.path(),
        token_file: token_file.as_deref(),
    });
    Err(answer(&server, &Arc::new(Shared::new(store, token, token_file))))
}

/// Answer requests until the server fails, and say why it did.
fn answer(server: &Server, shared: &Arc<Shared>) -> String {
    // tiny_http already runs a thread per connection, so this at most
    // doubles them.  A panic ends only its own request, which tiny_http then
    // answers with a 500.
    loop {
        let req = match server.recv() {
            Ok(req) => req,
            Err(e) => return format!("The server stopped: {e}"),
        };
        let shared = shared.clone();
        if let Err(e) = std::thread::Builder::new().name("http".into()).spawn(move || handle(&shared, req)) {
            log::error!("could not start a thread for a request: {e}");
        }
    }
}

/// Where the link's secret is kept.
fn key_file(store: &Store) -> PathBuf {
    store.path().with_file_name("web_token.txt")
}

/// The web view inside the app, for the window's "Play on phone".  Once
/// started it keeps its port until the app ends; turned off, it only says
/// so to who asks.
pub struct PhoneView {
    shared: Arc<Shared>,
    port: u16,
    thread: std::thread::JoinHandle<()>,
}

/// A link to the web view, and the network a phone must be on to open it
/// (its adapter's name).
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub url: String,
    pub network: String,
}

impl PhoneView {
    pub fn start(store: Store) -> Result<PhoneView, String> {
        PhoneView::start_on(store, "0.0.0.0", DEFAULT_PORT..DEFAULT_PORT + PORTS)
    }

    /// Listen on the first of `ports` that is free.
    fn start_on(store: Store, host: &str, ports: std::ops::Range<u16>) -> Result<PhoneView, String> {
        let mut why = String::new();
        let bound = ports.into_iter().find_map(|port| match Server::http((host, port)) {
            Ok(server) => Some((server, port)),
            Err(e) => {
                log::info!("port {port}: {e}");
                why = e.to_string();
                None
            }
        });
        let (server, port) = bound.ok_or_else(|| format!("Could not start the phone view: {why}"))?;
        let file = key_file(&store);
        let shared = Arc::new(Shared::new(store, token_from(&file), Some(file)));
        let run = {
            let shared = shared.clone();
            move || {
                let why = answer(&server, &shared);
                log::error!("phone view: {why}");
            }
        };
        let thread =
            std::thread::Builder::new().name("phone-view".into()).spawn(run).map_err(|e| format!("Could not start the phone view: {e}"))?;
        log::info!("phone view on port {port}");
        Ok(PhoneView { shared, port, thread })
    }

    /// It answers phones.
    pub fn is_on(&self) -> bool {
        !self.failed() && !lock(&self.shared.window).off
    }

    /// Its server ended by itself: only a new one helps.
    pub fn failed(&self) -> bool {
        self.thread.is_finished()
    }

    /// Turn it on, for links that open the slideshow `play` (its source and
    /// order), or the list.
    pub fn turn_on(&self, play: Option<(Roots, Sort)>) {
        let mut w = lock(&self.shared.window);
        (w.off, w.play) = (false, play);
    }

    /// The window took the slideshow of the folders `before` off the recent
    /// list for one of the folders `now` (see `State::change_folders`).
    pub fn folders_changed(&self, before: &Roots, now: &Roots) {
        lock(&self.shared.window).changed(before, now);
    }

    pub fn turn_off(&self) {
        lock(&self.shared.window).off = true;
        log::info!("phone view off");
        // The playlists of big folders take memory, and time to free.
        let old = std::mem::take(&mut *lock(&self.shared.playlists));
        std::thread::spawn(move || drop(old));
        lock(&KEPT_CONVERSIONS).clear();
    }

    /// Make a new link.  The old one stops working, for the phones that
    /// use it now too, or it stays if the new one cannot be kept: the next
    /// start would have the old one work again.
    pub fn new_link(&self) -> Result<(), String> {
        write_private(&key_file(&self.shared.store), &random_token())
            .map_err(|e| format!("Could not save a new link, so the old one still works: {e}"))?;
        let mut w = lock(&self.shared.window);
        (w.devices, w.came) = (Vec::new(), None);
        log::info!("phone view: new link");
        Ok(())
    }

    /// The devices with the page open, in the order they came.  Known while
    /// it is off too: their pages keep asking, and go on once it is on.
    pub fn devices(&self) -> Vec<Device> {
        lock(&self.shared.window).devices.iter().filter(|d| d.seen.elapsed() < PRESENT).cloned().collect()
    }

    /// When a phone last asked for something.
    pub fn asked(&self) -> Option<Instant> {
        lock(&self.shared.window).devices.iter().map(|d| d.seen).max()
    }

    /// Whether a phone came, after `since`, to play what a link opens.
    pub fn taken_over(&self, since: Instant) -> bool {
        lock(&self.shared.window).came.is_some_and(|t| t > since)
    }

    /// Whether `link` still works, as of the last request: another window
    /// may have made a new one.
    pub fn works(&self, link: &Link) -> bool {
        link.url.contains(&format!("?k={}", lock(&self.shared.token)))
    }

    /// The links to it, the likeliest network's first; none while the
    /// computer is on no network.
    pub fn links(&self) -> Vec<Link> {
        let play = lock(&self.shared.window).play.is_some();
        let token = self.shared.token();
        let link = |n: banner::Network| {
            let url = banner::link(&n.address, self.port, &token) + if play { "&play" } else { "" };
            Link { url, network: n.name }
        };
        banner::networks().shown.into_iter().map(link).collect()
    }
}

struct Shared {
    store: Store,
    /// The link's secret, as last read from `token_file`.
    token: Mutex<String>,
    /// None when the command line set the secret.
    token_file: Option<PathBuf>,
    /// Playlists, most recently used last.  Each sits in a slot of its own,
    /// so a slow build or delete holds up only requests for that playlist,
    /// and those wait for its one build instead of each scanning.
    playlists: Mutex<VecDeque<(PlaylistKey, Slot)>>,
    /// The latest deletes, oldest first, for undo.
    deleted: Mutex<VecDeque<Deleted>>,
    window: Mutex<Window>,
}

impl Shared {
    fn new(store: Store, token: String, token_file: Option<PathBuf>) -> Shared {
        Shared {
            store,
            token: Mutex::new(token),
            token_file,
            playlists: Mutex::default(),
            deleted: Mutex::default(),
            window: Mutex::default(),
        }
    }

    /// The link's secret now.  Read each time, as another window's new link
    /// ends the old one here too; while the file cannot be read, the last
    /// one counts.
    fn token(&self) -> String {
        let stored = self.token_file.as_deref().and_then(stored_token);
        let mut token = lock(&self.token);
        if let Some(t) = stored {
            *token = t;
        }
        token.clone()
    }
}

/// What the window and the web view it runs tell each other (see
/// `PhoneView`).  `--serve` leaves it as it is.
#[derive(Default)]
struct Window {
    off: bool,
    /// What a link with `play` opens: the slideshow that was on screen.
    play: Option<(Roots, Sort)>,
    /// Slideshows whose folders the window changed, as `Roots::key` tells
    /// them, and what each is now: pages that play one go on with that.
    changed: Vec<(String, Roots)>,
    /// When a phone last opened a link, or began to play what one opens.
    came: Option<Instant>,
    /// Who asked for something.
    devices: Vec<Device>,
}

/// A page asks for something every 20 seconds while it is on screen: one
/// that was silent for this long is closed, or its phone locked.
const PRESENT: Duration = Duration::from_secs(45);

/// A phone, or another device, with the page open.
#[derive(Clone)]
pub struct Device {
    pub address: Option<IpAddr>,
    /// What it is, as far as its browser says.
    pub name: &'static str,
    /// The slideshow it plays, at its slide; none while it shows the list.
    pub playing: Option<Session>,
    seen: Instant,
}

type DeviceId = (Option<IpAddr>, &'static str);

impl Window {
    /// The device that asks for something now.
    fn device(&mut self, id: DeviceId) -> &mut Device {
        let now = Instant::now();
        let at = self.devices.iter().position(|d| (d.address, d.name) == id).unwrap_or_else(|| {
            self.devices.push(Device { address: id.0, name: id.1, playing: None, seen: now });
            self.devices.len() - 1
        });
        let d = &mut self.devices[at];
        d.seen = now;
        d
    }

    /// The device plays `s` now, or shows the list.
    fn plays(&mut self, id: DeviceId, s: Option<Session>) {
        let opened = self.opens(&s);
        let before = std::mem::replace(&mut self.device(id).playing, s);
        if opened && !self.opens(&before) {
            self.came = Some(Instant::now());
        }
    }

    /// The slideshow of the folders `before` has the folders `now` instead.
    fn changed(&mut self, before: &Roots, now: &Roots) {
        let key = before.key();
        // Opened again since, and changed again: this is what it is now.
        self.changed.retain(|(changed, _)| *changed != key);
        self.changed.push((key, now.clone()));
        if let Some((play, _)) = self.play.as_mut().filter(|(play, _)| play.same(before)) {
            *play = now.clone();
        }
    }

    /// The `Roots::key` that the slideshow once of `key` has now.
    fn now(&self, key: String) -> String {
        self.changed.iter().fold(key, |key, (before, now)| if key == *before { now.key() } else { key })
    }

    /// Whether `s` is what a link opens.
    fn opens(&self, s: &Option<Session>) -> bool {
        self.play.as_ref().zip(s.as_ref()).is_some_and(|((source, sort), s)| s.same_as(source, *sort))
    }
}

/// What a browser runs on, as far as its User-Agent says: an iPad calls
/// itself a Mac.
fn device_name(agent: &str) -> &'static str {
    let names = [
        ("iPhone", "iPhone"),
        ("iPad", "iPad"),
        ("Android", if agent.contains("Mobile") { "Android phone" } else { "Android tablet" }),
        ("Windows", "Windows PC"),
        ("Macintosh", "Mac or iPad"),
        ("Linux", "Linux PC"),
    ];
    names.iter().find(|(mark, _)| agent.contains(mark)).map_or("Device", |(_, name)| name)
}

type Slot = Arc<PlaylistSlot>;

#[derive(Default)]
struct PlaylistSlot {
    playlist: Mutex<Option<Playlist>>,
    /// Held by an open that looks whether missing folders are back: others
    /// wait for what it finds.
    looking: Mutex<()>,
}

/// A file the web view moved to the trash.
struct Deleted {
    /// What the page sends back to undo it.
    undo: u64,
    key: PlaylistKey,
    id: u32,
    path: PathBuf,
    generation: u64,
}

/// Keep a delete for undo, in the order they were made, the oldest
/// dropped beyond `UNDO_DEPTH`.  A failed undo puts its delete back here.
fn remember(deleted: &Mutex<VecDeque<Deleted>>, d: Deleted) {
    let mut deleted = lock(deleted);
    let at = deleted.partition_point(|e| e.undo < d.undo);
    deleted.insert(at, d);
    if deleted.len() > UNDO_DEPTH {
        deleted.pop_front();
    }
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
            let device = authorize(shared, req, query)?;
            match p {
                "/api/recents" => {
                    lock(&shared.window).plays(device, None);
                    recents(shared)
                }
                "/api/playlist" => {
                    let (reply, s) = playlist_info(shared, query)?;
                    lock(&shared.window).plays(device, Some(s));
                    Ok(reply)
                }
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
            let device = authorize(shared, req, query)?;
            let body = read_body(req)?;
            match p {
                "/api/delete" => delete(shared, &body),
                "/api/undo-delete" => undo_delete(shared, &body),
                "/api/session" => {
                    let (reply, s) = save_position(shared, &body)?;
                    lock(&shared.window).plays(device, Some(s));
                    Ok(reply)
                }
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

    /// A whole number, in a body or as text in a query.
    fn number(&self, name: &str) -> Option<u64> {
        match self.0.get(name)? {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.parse().ok(),
            _ => None,
        }
    }

    /// The slide position `i`.
    fn index(&self) -> Result<usize, ApiError> {
        self.number("i").and_then(|i| usize::try_from(i).ok()).ok_or_else(|| api(400, "missing or invalid \"i\""))
    }

    /// The page of a document (from 0).
    fn page(&self) -> u32 {
        self.number("page").and_then(|p| u32::try_from(p).ok()).unwrap_or(0)
    }

    /// A file of one playlist build, as `item` names it: the build `g`
    /// (hexadecimal) and the file's id `f`.
    fn file(&self) -> Result<(u64, u32), ApiError> {
        let build = self.str("g").and_then(|g| u64::from_str_radix(g, 16).ok());
        let id = self.number("f").and_then(|f| u32::try_from(f).ok());
        build.zip(id).ok_or_else(|| api(400, "missing or invalid \"g\" or \"f\""))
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
    let token = shared.token();
    if query.str("k").is_some_and(|k| same_token(k, &token)) {
        // Without `play` it is a reload, or a bookmark: they show the list.
        let mut window = lock(&shared.window);
        if !window.off && query.0.contains_key("play") {
            window.came = Some(Instant::now());
        }
        r = r.with_header(header("Set-Cookie", &format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000")));
    }
    r
}

/// Whether a request may have what it asks for, and which device sent it.
fn authorize(shared: &Shared, req: &Request, query: &Args) -> Result<DeviceId, ApiError> {
    let mut candidates: Vec<&str> = query.str("k").into_iter().collect();
    for h in req.headers() {
        if h.field.equiv("X-Auth-Token") {
            candidates.push(h.value.as_str());
        } else if h.field.equiv("Cookie") {
            candidates.extend(h.value.as_str().split(';').filter_map(|part| part.trim().strip_prefix(COOKIE)?.strip_prefix('=')));
        }
    }
    let token = shared.token();
    if !candidates.iter().any(|c| same_token(c, &token)) {
        return Err(api(403, FORBIDDEN));
    }
    let agent = request_header(req, "User-Agent").unwrap_or_default();
    let device = (req.remote_addr().map(|a| a.ip()), device_name(&agent));
    let mut window = lock(&shared.window);
    window.device(device);
    if window.off { Err(api(423, TURNED_OFF)) } else { Ok(device) }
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

/// The token in `file`, if there is one that a link can hold.
fn stored_token(file: &Path) -> Option<String> {
    let t = std::fs::read_to_string(file).ok()?;
    let t = t.trim();
    valid_token(t).then(|| t.to_owned())
}

/// The stored token, or a new one (saved for next time).
fn token_from(file: &Path) -> String {
    if let Some(t) = stored_token(file) {
        return t;
    }
    if std::fs::read_to_string(file).is_ok_and(|t| !t.trim().is_empty()) {
        eprintln!("Ignoring the token in {}: it may only use A-Z a-z 0-9 - _ . ~", file.display());
    }
    let token = random_token();
    if let Err(e) = write_private(file, &token) {
        eprintln!("Could not save {}: {e}", file.display());
    }
    token
}

fn random_token() -> String {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).expect("the system random number generator");
    URL_SAFE_NO_PAD.encode(raw)
}

/// Write the token, for this user alone to read.  Whole or not at all: if it
/// fails, the old one is still there.
fn write_private(file: &Path, token: &str) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("tmp");
    // One left over may be open to others.
    let _ = std::fs::remove_file(&tmp);
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    writeln!(options.open(&tmp)?, "{token}")?;
    store::replace(&tmp, file)
}

// --- Sessions and playlists ---------------------------------------------------

fn encode_id(source: &Roots) -> String {
    URL_SAFE_NO_PAD.encode(source.to_text())
}

/// The `Roots::key` an id names.
fn decode_id(id: &str) -> Result<String, ApiError> {
    URL_SAFE_NO_PAD
        .decode(id.trim_end_matches('='))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|text| Roots::key_of_text(&text))
        .ok_or_else(|| api(400, "invalid slideshow id"))
}

/// The session a request names by `id` and `sort`, and the settings: its
/// most recent one without a `sort`.  A session no longer listed is 410
/// Gone, which the page tells apart from a missing file.
fn session(shared: &Shared, args: &Args) -> Result<(Session, Settings), ApiError> {
    let id = args.str("id").filter(|s| !s.is_empty()).ok_or_else(|| api(400, "missing \"id\""))?;
    let key = decode_id(id)?;
    let sort = args.str("sort").and_then(Sort::parse);
    let state = shared.store.load();
    let find = |key: &str| state.recents.iter().find(|s| sort.is_none_or(|sort| s.sort == sort) && s.source.key() == key);
    let s = find(&key).or_else(|| find(&lock(&shared.window).now(key)));
    Ok((s.cloned().ok_or_else(|| api(410, "this slideshow is no longer in the recent list"))?, state.settings))
}

/// What makes two sessions play the same slides in the same order.
type PlaylistKey = (String, SourceKind, Sort, u64, bool, u8);

fn playlist_key(s: &Session) -> PlaylistKey {
    (s.source.key(), s.kind, s.sort, s.seed, s.recursive, s.mask())
}

/// One session's slides in the desktop's order, shared by every request.
struct Playlist {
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
    /// Deletes and undos since the build, and files found gone.
    changes: u32,
    /// Deletes finished since the build (their files left, or stayed): a
    /// rescan begun after a delete took its slide may have read the folder
    /// before the file left.  Not part of the version, as nothing moves.
    settled: u32,
    /// Animations' loop lengths, read once.
    holds: HashMap<u32, u64>,
    /// A rescan is under way (see `with_playlist`).
    rebuilding: bool,
    /// A file came back from the trash that this build never listed, or
    /// one it listed was found gone or came back: scan again at the next
    /// open or position save, whatever the clock says.
    rescan: bool,
    /// The files taken out as gone, the latest `FORGOTTEN` (see
    /// `look_for_returns`).
    forgotten: Vec<PathBuf>,
}

/// Which playlists a request scans again (see `with_playlist`).
#[derive(Clone, Copy, PartialEq)]
enum Refresh {
    /// None: the request only reads or changes the playlist.
    No,
    /// One known to have changed: its list file written again, or marked
    /// to `rescan`.  A playing page's position saves, every few seconds.
    Changed,
    /// Also a folder scanned more than `FOLDER_REFRESH` ago: an open.
    Open,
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

    /// What `adopt` compares to learn whether a delete or undo landed during
    /// a rescan: the build, its deletes and undos begun, and its deletes
    /// finished.
    fn since(&self) -> (u64, u32, u32) {
        (self.generation, self.changes, self.settled)
    }

    /// Whether `refresh` scans the source again; `listed` is the list
    /// file's time now.
    fn stale(&self, refresh: Refresh, listed: Option<SystemTime>) -> bool {
        refresh != Refresh::No
            && (self.rescan
                || match self.kind {
                    SourceKind::List => listed != self.stamp,
                    SourceKind::Folder => refresh == Refresh::Open && self.built.elapsed() > FOLDER_REFRESH,
                })
    }

    fn total(&self) -> usize {
        self.coll.count(self.mask)
    }

    /// The file at position `i`, checked against the client's version.
    fn at(&self, i: usize, version: Option<&str>) -> Result<Slide, ApiError> {
        if version.is_some_and(|v| v != self.version()) {
            return Err(api(409, CHANGED));
        }
        let id = self.coll.at_rank(i, self.mask).ok_or_else(|| api(404, "position out of range"))?;
        Ok(Slide { id, path: self.coll.path(id), format: self.coll.format(id), generation: self.generation })
    }

    /// The file `item` named as `id` of build `generation`.  Unlike a
    /// position, deletes and undos of other files leave it alone, so a
    /// video's later byte ranges still find it; only a new build, or its own
    /// file leaving, makes it stale.
    fn file(&self, generation: u64, id: u32) -> Result<(PathBuf, Format), ApiError> {
        // Indexed: still listed, so not deleted or gone.  It also checks the
        // id is in range before `matches` looks it up.
        if generation != self.generation || !(self.coll.is_indexed(id) && self.coll.matches(id, self.mask)) {
            return Err(api(409, CHANGED));
        }
        Ok((self.coll.path(id), self.coll.format(id)))
    }

    /// Take slide `i` out before its file goes to the trash, checked against
    /// the client's version.  The version moves on at once, so a second
    /// delete of the same slide (a double tap, another phone) gets 409
    /// instead of trashing the file again.
    fn take(&mut self, i: usize, version: &str) -> Result<Slide, ApiError> {
        let sl = self.at(i, Some(version))?;
        self.coll.remove(sl.id);
        self.changes += 1;
        Ok(sl)
    }

    /// Finish a delete begun by `take`: unless its file `left` (for the
    /// trash, or before, deleted or moved by another program), the slide
    /// goes back.  A rescan swapped in meanwhile may list the file again,
    /// having read its folder before the file left; there it is found by
    /// path and taken out.  Returns the build and id the file left, for
    /// undo.
    fn finish_delete(&mut self, sl: &Slide, left: bool) -> (u64, u32) {
        self.settled += 1;
        if self.generation == sl.generation {
            if !left {
                self.coll.restore(sl.id);
                self.changes += 1;
            }
        } else if left && let Some((_, id)) = self.search(self.is(&sl.path)) {
            self.coll.remove(id);
            self.changes += 1;
            return (self.generation, id);
        }
        (sl.generation, sl.id)
    }

    /// Put back a file whose delete was undone, and return its position.
    /// Ids name files only within one build: in another, the file is found
    /// by path, and if that build's scan missed it while it was in the
    /// trash, the next open scans again.
    fn finish_undo(&mut self, d: &Deleted) -> Option<usize> {
        let id = if self.generation == d.generation {
            self.coll.restore(d.id);
            self.changes += 1;
            Some(d.id)
        } else {
            let found = self.search(self.is(&d.path)).map(|(_, id)| id);
            self.rescan |= found.is_none();
            found
        };
        id.and_then(|id| self.coll.rank(id, self.mask))
    }

    /// The files a page shows from position `i` before its next save: the
    /// one before, this one and the next `AHEAD`, of a folder (see
    /// `forget`).  With the build they belong to.
    fn near(&self, i: usize) -> (u64, Vec<(u32, PathBuf)>) {
        let total = self.total();
        let span = if self.kind == SourceKind::Folder { total.min(AHEAD + 2) } else { 0 };
        let ids = (0..span).filter_map(|k| self.coll.at_rank((i + total - 1 + k) % total, self.mask));
        (self.generation, ids.map(|id| (id, self.coll.path(id))).collect())
    }

    /// Take out a folder's file that another program deleted or moved, as a
    /// delete of it here would: the version moves on, so pages reload, and
    /// the folder is scanned again, for the file under a new name.  A list
    /// keeps its missing files in their places, as the window does: what it
    /// holds changes when the list file does.  Whether it was taken out.
    fn forget(&mut self, generation: u64, id: u32) -> bool {
        let out = self.kind == SourceKind::Folder && generation == self.generation && self.coll.is_indexed(id) && self.coll.remove(id);
        if out {
            self.changes += 1;
            self.rescan = true;
            self.gone(self.coll.path(id));
        }
        out
    }

    /// Remember a file taken out because it was gone, to bring it back
    /// once it is there again.
    fn gone(&mut self, path: PathBuf) {
        if !self.forgotten.contains(&path) {
            if self.forgotten.len() == FORGOTTEN {
                self.forgotten.remove(0);
            }
            self.forgotten.push(path);
        }
    }

    /// Where the session resumes: its saved file if still there, else what
    /// follows it, or in an order that does not tell, its saved position.
    fn resume(&self, s: &Session) -> usize {
        let hint = s.last_index.unwrap_or(0).min(self.total().saturating_sub(1));
        let Some(want) = &s.last_path else { return hint };
        let rank = |id| self.coll.rank(id, self.mask);
        let is_want = self.is(want);
        // Usually the saved position still holds the file.
        if self.coll.at_rank(hint, self.mask).is_some_and(&is_want) {
            return hint;
        }
        // Or the file is the one registered when the playlist was built.
        if let Some(k) = self.start.filter(|&id| is_want(id)).and_then(rank) {
            return k;
        }
        if let Some(place) = self.coll.place(want) {
            return self.coll.from(place, self.mask).and_then(rank).unwrap_or(hint);
        }
        // Searching every position is the rare fallback.
        if want.is_file() { self.search(is_want).map_or(hint, |(k, _)| k) } else { hint }
    }

    /// Whether a file is `want`, as this system compares paths.  The name
    /// first: it needs no allocation (outside Windows).
    fn is(&self, want: &Path) -> impl Fn(u32) -> bool + '_ {
        let key = crate::collection::path_key(&want.to_string_lossy());
        let name = crate::collection::path_key(&want.file_name().unwrap_or_default().to_string_lossy());
        move |id| {
            let n = self.coll.name(id);
            (if cfg!(windows) { n.to_lowercase() == name } else { n == name })
                && crate::collection::path_key(&self.coll.path(id).to_string_lossy()) == key
        }
    }

    /// The first position (and id) whose file passes `test`, trying every
    /// position: about a microsecond each.
    fn search(&self, test: impl Fn(u32) -> bool) -> Option<(usize, u32)> {
        (0..self.total()).find_map(|k| self.coll.at_rank(k, self.mask).filter(|&id| test(id)).map(|id| (k, id)))
    }

    /// A fingerprint of the files listed, in order: two builds with the same
    /// one list the same files in the same order.  About a microsecond a
    /// file.
    fn listing(&self) -> u64 {
        let mut h = Xxh3Default::new();
        for id in (0..self.total()).filter_map(|k| self.coll.at_rank(k, self.mask)) {
            h.update(self.coll.path(id).as_os_str().as_encoded_bytes());
            // No path holds a NUL, so this keeps paths apart.
            h.update(&[0]);
        }
        h.digest()
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Read a session's source to the end into a collection.
fn build(s: &Session, settings: &Settings) -> Result<Playlist, ApiError> {
    // Of several folders, one that is there will do.
    let stamp = s.source.iter().find_map(|path| modified(path)).ok_or_else(|| {
        api(404, format!("{} cannot be found: it was moved or deleted, or its drive is not connected", s.source.listed(", ")))
    })?;
    let mut src = crate::app::source::open(s, crate::app::source::start_file(s), settings, Arc::new(|| {}));
    let coll = &mut src.coll;
    src.inbox.drain_to_end(|m| coll.apply(m));
    // A filter needs GIF, WebP and PNG files filed by what they are.
    coll.check_categories_now(s.mask());
    Ok(Playlist {
        kind: s.kind,
        mask: s.mask(),
        start: src.start,
        coll: src.coll,
        stamp: Some(stamp),
        built: Instant::now(),
        generation: getrandom::u64().expect("the system random number generator"),
        changes: 0,
        settled: 0,
        holds: HashMap::new(),
        rebuilding: false,
        rescan: false,
        forgotten: Vec::new(),
    })
}

/// A new playlist for `adopt`, and its `listing`, worked out here like the
/// scan: outside any lock.
fn rebuild(s: &Session, settings: &Settings) -> Result<(Playlist, u64), ApiError> {
    let p = build(s, settings)?;
    let listing = p.listing();
    Ok((p, listing))
}

/// Run `f` on the session's playlist, built first if need be.  One whose
/// source may have changed, as `refresh` asks, is rescanned in the
/// background: a big folder takes a while, and until the new playlist is
/// swapped in (see `adopt`) the old one serves.  The new version then makes
/// clients reload, staying on the file they show.
fn with_playlist<T>(
    shared: &Shared,
    s: &Session,
    settings: &Settings,
    refresh: Refresh,
    f: impl FnOnce(&mut Playlist) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    // Before the playlist is locked: a slow drive holds up only this request.
    let listed = if refresh != Refresh::No && s.kind == SourceKind::List { modified(&s.source[0]) } else { None };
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
    if refresh == Refresh::Open {
        play_what_is_back(&slot, s, settings);
    }
    let mut p = lock_slot(&slot);
    match p.as_mut() {
        None => *p = Some(build(s, settings)?),
        Some(old) if !old.rebuilding && old.stale(refresh, listed) => {
            old.rebuilding = true;
            let since = old.since();
            let (slot, s, settings) = (slot.clone(), s.clone(), settings.clone());
            std::thread::spawn(move || {
                let fresh = rebuild(&s, &settings);
                adopt(&mut lock_slot(&slot), fresh, since);
            });
        }
        Some(_) => {}
    }
    f(p.as_mut().expect("built above"))
}

/// If the playlist was made without a folder that can be read now (its
/// drive is connected again), make it anew: this open plays that already,
/// however long it takes to scan.  Requests of pages that play the old one
/// are served meanwhile.
fn play_what_is_back(slot: &Slot, s: &Session, settings: &Settings) {
    let missing = || lock_slot(slot).as_ref().map(|p| p.coll.stats.missing.clone()).unwrap_or_default();
    if missing().is_empty() {
        return;
    }
    let _turn = lock(&slot.looking);
    let asks = missing().into_iter().map(|m| move || std::fs::read_dir(m.path).is_ok());
    if !drives::ask(asks).by(Instant::now() + drives::ANSWER).any(|(_, there)| there) {
        return;
    }
    let since = lock_slot(slot).as_ref().map(Playlist::since);
    if let Some(since) = since {
        let fresh = rebuild(s, settings);
        adopt(&mut lock_slot(slot), fresh, since);
    }
}

/// Put a rescan's playlist (and its `listing`) in the slot, in place of the
/// one it was started from (`since`: that one's `Playlist::since`), unless
/// that would lose something:
/// - Deletes or undos begun or finished during the scan, which may have
///   read their folders before the files left or came back: the old
///   playlist stays.  It is still stale, so the next open scans again.
/// - The scan found the same files in the same order: the old playlist
///   stays, so clients keep their version and their videos play on.
/// - Another build took its place (a request panicked): that one is as new.
///
/// The new playlist looks for the files the old one took out as gone.  A
/// failed scan (the source is gone) drops the playlist, so the next request
/// builds it again and reports why.
fn adopt(slot: &mut Option<Playlist>, fresh: Result<(Playlist, u64), ApiError>, since: (u64, u32, u32)) {
    let Some(old) = slot.as_mut() else {
        *slot = fresh.ok().map(|(p, _)| p);
        return;
    };
    if old.generation != since.0 {
        return;
    }
    old.rebuilding = false;
    if old.since() != since {
        return;
    }
    match fresh {
        // The old listing is read under the lock, but only when the counts
        // agree: about a microsecond a file.
        Ok((new, listing)) if new.total() == old.total() && listing == old.listing() => {
            old.built = new.built;
            old.stamp = new.stamp;
            old.coll.stats = new.coll.stats;
            old.rescan = false;
        }
        Ok((mut new, _)) => {
            new.forgotten = std::mem::take(&mut old.forgotten);
            *slot = Some(new);
        }
        Err(_) => *slot = None,
    }
}

/// A playlist's slot, locked.  A request that panicked while holding it may
/// have left the playlist half changed, so it is dropped and built again.
fn lock_slot(slot: &Slot) -> MutexGuard<'_, Option<Playlist>> {
    slot.playlist.lock().unwrap_or_else(|poisoned| {
        slot.playlist.clear_poison();
        let mut p = poisoned.into_inner();
        *p = None;
        p
    })
}

/// Lock a mutex whose data a panic cannot leave half changed.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// --- API -----------------------------------------------------------------------

fn recents(shared: &Shared) -> Result<Reply, ApiError> {
    let play = lock(&shared.window).play.clone();
    let recents = shared.store.load().recents;
    // A drive that does not answer may have its folders: opening one tells.
    let folders: HashSet<&PathBuf> = recents.iter().flat_map(|s| s.source.iter()).collect();
    let asks = folders.into_iter().cloned().map(|path| move || (!path.exists()).then_some(path));
    let gone: HashSet<PathBuf> = drives::ask(asks).by(Instant::now() + drives::ANSWER).filter_map(|(_, gone)| gone).collect();
    let items: Vec<Value> = recents
        .iter()
        .map(|s| {
            let paths: Vec<String> = s.source.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let there: Vec<bool> = s.source.iter().map(|p| !gone.contains(p)).collect();
            let exists = there.contains(&true);
            let mut details = paths.clone();
            if !exists {
                details.push("Not found - it was moved or deleted".into());
            } else {
                details.iter_mut().zip(there).filter(|(_, there)| !there).for_each(|(path, _)| path.push_str(" (not found)"));
            }
            json!({
                "id": encode_id(&s.source),
                "name": s.name(),
                "sort": s.sort,
                "order": s.order(),
                "meta": s.summary(),
                "kind": s.kind,
                "paths": paths,
                "details": details,
                "exists": exists,
                // What a link with `play` opens.
                "play": play.as_ref().is_some_and(|(source, sort)| s.same_as(source, *sort)),
            })
        })
        .collect();
    Ok(json_reply(200, &json!({ "items": items })))
}

/// Open a slideshow.  Besides the answer, what the page plays from now on,
/// for the window.
fn playlist_info(shared: &Shared, args: &Args) -> Result<(Reply, Session), ApiError> {
    let (s, settings) = session(shared, args)?;
    // A reload after the mapping changed names the slide on screen, so it
    // stays on that file rather than its position.
    let anchor = if args.0.contains_key("i") { on_screen(&s, args)? } else { s.clone() };
    look_for_returns(shared, &s, &settings)?;
    let (total, index, version, page, path, note) = with_playlist(shared, &s, &settings, Refresh::Open, |p| {
        let i = p.resume(&anchor);
        // Its page is of the file saved, not of one in its place.
        let same = anchor.last_path.as_ref().is_some_and(|want| p.coll.at_rank(i, p.mask).is_some_and(p.is(want)));
        let page = if same { anchor.last_page } else { 0 };
        Ok((p.total(), i, p.version(), page, p.at(i, None).ok().map(|sl| sl.path), p.coll.stats.playing_without()))
    })?;
    let reply = json_reply(
        200,
        &json!({
            "id": encode_id(&s.source),
            "name": s.name(),
            "path": s.source.listed("\n"),
            "note": note,
            "sort": s.sort,
            "seed": s.seed,
            "total": total,
            "index": index,
            "page": page,
            "version": version,
            "duration": s.duration,
            "meta": s.summary(),
            "can_delete": settings.phones_can_delete,
        }),
    );
    Ok((reply, Session { last_path: path, last_index: Some(index), last_page: page, total: Some(total), ..s }))
}

/// The slide a page has on screen, as session `s` resumed there: its
/// position `i`, its file `at`, which a delete elsewhere does not move, and
/// the `page` of it.
fn on_screen(s: &Session, args: &Args) -> Result<Session, ApiError> {
    Ok(Session { last_path: args.str("at").map(PathBuf::from), last_index: Some(args.index()?), last_page: args.page(), ..s.clone() })
}

fn item(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
    let (s, settings) = session(shared, args)?;
    let i = args.index()?;
    let sl = with_playlist(shared, &s, &settings, Refresh::No, |p| p.at(i, args.str("v")))?;
    let exists = sl.path.is_file();
    // Another program deleted or moved it: it leaves a folder's slideshow,
    // with any others gone near it, and the page reloads.
    if !exists && ops::gone(&sl.path) {
        let near = with_playlist(shared, &s, &settings, Refresh::No, |p| Ok(p.near(i)))?;
        if forget_gone(shared, &s, &settings, near)? {
            return Err(api(409, CHANGED));
        }
    }
    // An animation holds its slide for one full loop (the client shows the
    // slide for whichever is longer, this or the slide time).  Read once,
    // outside the playlist's lock: a GIF is read to its end.
    let cached = with_playlist(shared, &s, &settings, Refresh::No, |p| Ok(p.holds.get(&sl.id).copied()))?;
    let hold = cached.unwrap_or_else(|| {
        // A decoder bug must cost the loop length, not the request.
        let ms = std::panic::catch_unwind(|| anim::loop_ms(&sl.path, sl.format)).ok().flatten().unwrap_or(0);
        let _ = with_playlist(shared, &s, &settings, Refresh::No, |p| Ok(p.holds.insert(sl.id, ms)));
        ms
    });
    // What keeps a document from opening is told in place of its picture.
    let pages = match sl.format {
        Format::Pdf => std::panic::catch_unwind(|| pdf::pages(&sl.path)).ok().and_then(Result::ok).unwrap_or(1),
        _ => 1,
    };
    Ok(json_reply(
        200,
        &json!({
            "i": i,
            "name": sl.path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
            "path": sl.path.to_string_lossy(),
            "exists": exists,
            "hold_ms": hold,
            "pages": pages,
            "kind": if sl.format.is_video() { "video" } else { "image" },
            // Where `media` finds its picture or video.
            "g": format!("{:x}", sl.generation),
            "f": sl.id,
            // Converted on the PC: the page then names itself (see `Client`).
            "converted": native_type(&sl.path, sl.format).is_none(),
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

/// A slide's picture or video, by build and file id (see `Playlist::file`),
/// and page.
fn media(shared: &Shared, req: &Request, args: &Args) -> Result<Reply, ApiError> {
    let (s, settings) = session(shared, args)?;
    let (generation, id) = args.file()?;
    let (path, format) = with_playlist(shared, &s, &settings, Refresh::No, |p| p.file(generation, id))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Ok(file) = File::open(&path) else {
        // Another program deleted or moved it: it leaves a folder's
        // slideshow, and the page reloads.
        let left = left_folder(&s, &path) && with_playlist(shared, &s, &settings, Refresh::No, |p| Ok(p.forget(generation, id)))?;
        return Err(if left { api(409, CHANGED) } else { api(404, format!("file not found: {name}")) });
    };
    let meta = file.metadata().map_err(|e| api(500, e.to_string()))?;
    let len = meta.len();
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let page = args.page();
    // Each page of a document is a picture of its own.
    let etag = if page == 0 { format!("\"{mtime:x}-{len:x}\"") } else { format!("\"{mtime:x}-{len:x}-{page:x}\"") };
    // No max-age: the file may be edited on the PC under the same name, so
    // the browser revalidates (cheaply, with the ETag) every time.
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
            let client = (req.remote_addr().map(|a| a.ip()), args.number("p"));
            match converted(&path, format, page, &etag, client, request_header(req, "Range").is_some()) {
                Some(Ok((body, ctype))) => {
                    let len = body.len() as u64;
                    ranged(req, Cursor::new(body), len, ctype)?
                }
                Some(Err(e)) => return Err(api(500, format!("could not convert {name}: {e}"))),
                // Answered here, as nothing failed for `handle` to log.
                None => return Ok(json_reply(503, &json!({ "error": SUPERSEDED }))),
            }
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

/// A conversion's outcome: the picture and its type, or why it failed.
type Converted = Result<(Arc<[u8]>, &'static str), String>;

/// How many of the latest conversions are kept, in how many bytes at most
/// (but always the latest).
const KEPT: usize = 4;
const KEPT_BYTES: usize = 64 << 20;

/// The latest conversions, newest last, by file and ETag.  A page asks
/// for a picture again right after asking why it did not load, and other
/// pages ask under addresses of their own (`p`), which the browser's cache
/// cannot share: they get it from here rather than decoding it again.
static KEPT_CONVERSIONS: Mutex<VecDeque<(PathBuf, String, Converted)>> = Mutex::new(VecDeque::new());

/// Page `page` of `path` as it is now (`etag`), converted (see `convert`)
/// or kept from a recent conversion; `None` when its page moved on first.
/// A failure kept answers only a page asking why it failed (`probe`): one
/// asked for again is tried again, as it may have failed in passing.
fn converted(path: &Path, format: Format, page: u32, etag: &str, client: Client, probe: bool) -> Option<Converted> {
    let find = |failures: bool| {
        let kept = lock(&KEPT_CONVERSIONS);
        kept.iter().rev().find(|(p, e, c)| p == path && e == etag && (failures || c.is_ok())).map(|(_, _, c)| c.clone())
    };
    if let Some(c) = find(probe) {
        return Some(c);
    }
    // Kept (below) before it ends, so the conversion it may have waited
    // for is found here.
    let _converting = Converting::start(path, etag);
    if let Some(c) = find(probe) {
        return Some(c);
    }
    let c = match convert(path, format, page, client) {
        Ok(Some((body, ctype))) => Ok((Arc::from(body), ctype)),
        // Its page moved on.
        Ok(None) => return None,
        Err(e) => Err(e),
    };
    let mut kept = lock(&KEPT_CONVERSIONS);
    kept.retain(|(p, e, _)| !(p == path && e == etag));
    kept.push_back((path.to_owned(), etag.to_owned(), c.clone()));
    let mut bytes: usize = kept.iter().map(|(_, _, c)| c.as_ref().map_or(0, |(b, _)| b.len())).sum();
    while kept.len() > KEPT || (kept.len() > 1 && bytes > KEPT_BYTES) {
        bytes -= kept.pop_front().and_then(|(_, _, c)| c.ok()).map_or(0, |(b, _)| b.len());
    }
    Some(c)
}

/// The conversions under way, by file and ETag.  Two pages asking for one
/// picture at once (two tabs, or a page and its probe) would otherwise
/// both decode it: the turn of a big one passes on when its decode ends,
/// before the picture is encoded and kept.
static CONVERTING: (Mutex<Vec<(PathBuf, String)>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());

/// A conversion under way (see `CONVERTING`), until dropped.
struct Converting(PathBuf, String);

impl Converting {
    /// Waits until no conversion of `path` as it is now (`etag`) is under
    /// way, then marks this one as under way.
    fn start(path: &Path, etag: &str) -> Converting {
        let (under_way, ended) = &CONVERTING;
        let same = |(p, e): &(PathBuf, String)| p == path && e == etag;
        let mut list = ended.wait_while(lock(under_way), |l| l.iter().any(same)).unwrap_or_else(PoisonError::into_inner);
        list.push((path.to_owned(), etag.to_owned()));
        Converting(path.to_owned(), etag.to_owned())
    }
}

impl Drop for Converting {
    fn drop(&mut self) {
        let (under_way, ended) = &CONVERTING;
        lock(under_way).retain(|(p, e)| !(*p == self.0 && *e == self.1));
        ended.notify_all();
    }
}

/// Decode a picture browsers cannot show and encode it as JPEG (or PNG when
/// it has transparency).  `None` when it was too big to convert beside
/// another and, before its turn came, `client` moved on (see `big_turn`).
fn convert(path: &Path, format: Format, page: u32, client: Client) -> Result<Option<(Vec<u8>, &'static str)>, String> {
    let mut slot = Some(Turn::take());
    // A decode too big to run beside another waits for its turn without a
    // slot, so smaller pictures convert meanwhile, and then decodes in one.
    // The turn always comes first: a decode that holds a slot never waits
    // for the turn, so neither can wait for the other for ever.
    let go = &mut |big: bool| {
        if !big {
            return Go::Now(None);
        }
        drop(slot.take());
        let Some(turn) = big_turn(client) else { return Go::NotNow };
        slot.get_or_insert_with(Turn::take);
        Go::Now(Some(turn))
    };
    // A decoder bug must cost one picture, as in the window.
    let decoded = std::panic::catch_unwind(AssertUnwindSafe(|| still::decode_when(path, format, page, Some(CONVERT_BOUND), go)))
        .map_err(|_| "the decoder crashed on this file".to_owned())?
        .map_err(|e| e.0)?;
    let Some(still) = decoded else { return Ok(None) };
    let px = still.pixels;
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
    Ok(Some((out.into_inner(), ctype)))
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

/// Who asked for a conversion: a page, by its device's address and the id
/// it made itself when it loaded (`p`).  Two tabs on a phone, or phones
/// behind one router, share an address; a client that sends no id counts
/// as one with its address.
type Client = (Option<IpAddr>, Option<u64>);

/// A big conversion waiting for the turn.
struct Waiting {
    client: Client,
    ticket: u64,
    /// How often a newer one of its client had the turn first.
    passed: u32,
}

/// How often a conversion may be passed over by newer ones of its client
/// before it goes next: a client asking for several pictures at once (a
/// page without an id, two tabs on one) would otherwise keep one waiting
/// for as long as it asks for others.
const PASSED: u32 = 2;

/// The big conversions waiting for the turn (see `big_turn`).
struct Line {
    /// Tickets given out, in the order the conversions came.
    next: u64,
    /// The conversions waiting, oldest first.
    waiting: Vec<Waiting>,
    /// One of them waits for this process's turn, for whichever goes next.
    fetching: bool,
    /// The turn, fetched for the conversion that goes next.
    given: Option<(u64, BigTurn)>,
    /// Clients in the order they last had the turn, the latest last.
    served: VecDeque<Client>,
}

/// How many clients `Line::served` remembers; those it forgot go first, as
/// they had the turn longer ago.
const SERVED: usize = 64;

static LINE: (Mutex<Line>, Condvar) =
    (Mutex::new(Line { next: 0, waiting: Vec::new(), fetching: false, given: None, served: VecDeque::new() }), Condvar::new());

impl Line {
    /// Whether the conversion `ticket` has two newer of the same client
    /// waiting behind it.  A page asks for the slide on screen and at most
    /// one neighbour still to load, so it has moved on from this one.
    fn superseded(&self, client: Client, ticket: u64) -> bool {
        self.waiting.iter().filter(|w| w.client == client && w.ticket > ticket).count() >= 2
    }

    /// The conversion to go next: of the client that had the turn longest
    /// ago, or never, the oldest passed over `PASSED` times, or else the
    /// newest.
    fn next_up(&self) -> Option<u64> {
        let since = |client: &Client| self.served.iter().position(|c| c == client);
        let client = self.waiting.iter().min_by_key(|w| (since(&w.client), w.ticket))?.client;
        let mut mine = self.waiting.iter().filter(|w| w.client == client);
        mine.clone().find(|w| w.passed >= PASSED).or_else(|| mine.next_back()).map(|w| w.ticket)
    }

    /// The conversion `ticket` leaves the line, with the turn if `went`:
    /// then it passed over the older ones of its client.
    fn leave(&mut self, client: Client, ticket: u64, went: bool) {
        self.waiting.retain(|w| w.ticket != ticket);
        if went {
            for w in self.waiting.iter_mut().filter(|w| w.client == client && w.ticket < ticket) {
                w.passed += 1;
            }
            self.served.retain(|&c| c != client);
            self.served.push_back(client);
            if self.served.len() > SERVED {
                self.served.pop_front();
            }
        }
    }
}

/// Wait for the turn of a big conversion asked for by `client`; `None` if
/// the client moves on first (see `Line::superseded`).  Browsers give no
/// sign that they stopped waiting for a picture, so without this quick taps
/// through big photos would have each decoded, in the order asked, before
/// the one on screen, and each would cost the window a turn.  The newest a
/// client asked for goes first, unless an older one has been passed over
/// too often, and clients take turns.  One conversion waits for this
/// process's turn for all, and gives it to the one next up when it comes,
/// so one superseded meanwhile does not take it.
fn big_turn(client: Client) -> Option<BigTurn> {
    let (line, changed) = &LINE;
    let wait = |l| changed.wait(l).unwrap_or_else(PoisonError::into_inner);
    let mut l = lock(line);
    let ticket = l.next;
    l.next += 1;
    l.waiting.push(Waiting { client, ticket, passed: 0 });
    // Older ones of this client may be superseded now.
    changed.notify_all();
    loop {
        if l.given.as_ref().is_some_and(|&(t, _)| t == ticket) {
            l.leave(client, ticket, true);
            return l.given.take().map(|(_, turn)| turn);
        }
        if l.superseded(client, ticket) {
            l.leave(client, ticket, false);
            return None;
        }
        if l.fetching {
            l = wait(l);
            continue;
        }
        l.fetching = true;
        drop(l);
        let turn = BigTurn::take();
        l = lock(line);
        l.fetching = false;
        // So that another fetches the next turn, and the one next up wakes.
        changed.notify_all();
        let next = l.next_up().expect("this conversion is waiting");
        if next == ticket {
            l.leave(client, ticket, true);
            return Some(turn);
        }
        l.given = Some((next, turn));
    }
}

fn delete(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
    let (s, settings) = session(shared, args)?;
    if !settings.phones_can_delete {
        return Err(api(405, NO_DELETES));
    }
    let i = args.index()?;
    // The version is required: a missing one never matches, so a delete
    // cannot land on whatever file the position names by now.
    let sl = with_playlist(shared, &s, &settings, Refresh::No, |p| p.take(i, args.str("v").unwrap_or("")))?;
    // Trashed outside the playlist's lock: the Recycle Bin can be slow.
    let trashed = ops::delete(&sl.path);
    // A file another program deleted or moved meanwhile leaves the
    // slideshow all the same, with nothing to undo, as in the window.
    let gone = trashed.is_err() && ops::gone(&sl.path);
    let finished = with_playlist(shared, &s, &settings, Refresh::No, |p| {
        if gone {
            p.gone(sl.path.clone());
        }
        Ok((p.finish_delete(&sl, trashed.is_ok() || gone), p.total(), p.version()))
    });
    let undo = match &trashed {
        Ok(()) => {
            log::info!("moved to the trash: {}", sl.path.display());
            // Remembered even if the playlist is gone by now: the file is in
            // the trash all the same.
            let (generation, id) = finished.as_ref().map_or((sl.generation, sl.id), |f| f.0);
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let undo = NEXT.fetch_add(1, Ordering::Relaxed);
            remember(&shared.deleted, Deleted { undo, key: playlist_key(&s), id, path: sl.path.clone(), generation });
            Some(undo)
        }
        Err(e) => {
            log::warn!("could not delete {}: {e}", sl.path.display());
            if !gone {
                // The reason alone, as the page puts the file's name before
                // it.  Answered here, as `handle` would log an error again.
                return Ok(json_reply(500, &json!({ "error": ops::reason(e) })));
            }
            None
        }
    };
    let (_, total, version) = finished?;
    Ok(json_reply(
        200,
        &json!({
            "ok": true,
            "gone": gone,
            "total": total,
            "index": if i < total { i } else { 0 },
            "version": version,
            "path": sl.path.to_string_lossy(),
            "undo": undo,
        }),
    ))
}

/// Bring back a file this server deleted, as the window's Ctrl+Z does.
/// Only the latest deletes, each once, and into the session it left.  One
/// that fails while the file is still in the trash can be tried again.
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
    // Outside any lock: the Recycle Bin can be slow.  The error is the
    // reason alone, as the page puts the file's name before it.  `restore`
    // has logged it with the path, so it is answered here rather than as
    // an error, which `handle` would log again.
    if let Err(e) = ops::restore(&d.path) {
        if !e.retry {
            return Err(api(404, e.message));
        }
        remember(&shared.deleted, d);
        return Ok(json_reply(500, &json!({ "error": e.message })));
    }
    log::info!("restored from the trash: {}", d.path.display());
    with_playlist(shared, &s, &settings, Refresh::No, |p| {
        let index = p.finish_undo(&d);
        Ok(json_reply(200, &json!({ "ok": true, "total": p.total(), "index": index, "version": p.version() })))
    })
}

/// Checkpoint the web viewer's position (and duration) into the session.
/// The page names the file it shows (`at`) besides its position (`i`), as
/// its numbering may be behind another device's delete: the file is saved
/// where it is now, or the position if it is not listed.  The answer's
/// version tells the page whether its numbering is behind.  A playing page
/// saves every few seconds, so each save also looks for what changed: a
/// list file written again, files another program deleted or moved among
/// those the page shows next (`Playlist::near`), and files taken out as
/// gone that are back.  Besides the answer, what the page plays.
fn save_position(shared: &Shared, args: &Args) -> Result<(Reply, Session), ApiError> {
    let (s, settings) = session(shared, args)?;
    let anchor = on_screen(&s, args)?;
    look_for_returns(shared, &s, &settings)?;
    let near = with_playlist(shared, &s, &settings, Refresh::Changed, |p| Ok(p.near(p.resume(&anchor))))?;
    forget_gone(shared, &s, &settings, near)?;
    let (path, i, total, version) = with_playlist(shared, &s, &settings, Refresh::No, |p| {
        let i = p.resume(&anchor);
        Ok((p.at(i, None).ok().map(|sl| sl.path), i, p.total(), p.version()))
    })?;
    // Of the file that was on screen, not of the one that took its place.
    let page = if anchor.last_path == path { anchor.last_page } else { 0 };
    let s = Session { last_path: path, last_index: Some(i), last_page: page, total: Some(total), ..s };
    // Without a file there is nothing left to save a place in; the version
    // tells the page.  A page that only says it is still there must not put
    // its place over one saved elsewhere since.
    let still = args.0.get("still") == Some(&Value::Bool(true));
    let ok = s.last_path.is_some() && (still || save_place(shared, &s, args));
    let answer = json!({ "ok": ok, "index": i, "total": total, "version": version, "can_delete": settings.phones_can_delete });
    Ok((json_reply(200, &answer), s))
}

/// Save where `s` is, and the slide time a page changed; false once the
/// slideshow left the recent list.
fn save_place(shared: &Shared, s: &Session, args: &Args) -> bool {
    let duration = args.0.get("duration").and_then(Value::as_f64).map(store::clamp_duration);
    let place = |s: &Session| (s.last_path.clone(), s.last_index, s.last_page, s.total);
    let mut found = false;
    shared.store.edit(|st| {
        let same = |x: &Session| x.same_as(&s.source, s.sort) && place(x) == place(s) && duration.is_none_or(|d| d == x.duration);
        // Nothing to write when it is the most recent already.
        if st.recents.first().is_some_and(same) {
            found = true;
            return;
        }
        // Watching makes it the most recent, as in the window: Continue and
        // --last resume the slideshow watched last, wherever that was.
        if let Some(x) = st.touch(&s.source, s.sort) {
            (x.last_path, x.last_index, x.last_page, x.total) = place(s);
            if let Some(d) = duration {
                x.duration = d;
            }
            found = true;
        }
    });
    found
}

/// Take out of the session's playlist the files of `near` (see
/// `Playlist::near`) that another program deleted or moved.  They are
/// looked for outside the playlist's lock, as a drive can be slow.  Whether
/// any left.
fn forget_gone(shared: &Shared, s: &Session, settings: &Settings, near: (u64, Vec<(u32, PathBuf)>)) -> Result<bool, ApiError> {
    let (generation, files) = near;
    let gone: Vec<u32> = files.into_iter().filter(|(_, path)| left_folder(s, path)).map(|(id, _)| id).collect();
    if gone.is_empty() {
        return Ok(false);
    }
    with_playlist(shared, s, settings, Refresh::No, |p| Ok(gone.into_iter().filter(|&id| p.forget(generation, id)).count() > 0))
}

/// Look for the files the session's playlist took out as gone (see
/// `Playlist::gone`), outside its lock, as a drive can be slow.  One that
/// is there again (put back by the window's Ctrl+Z, from the trash, or
/// moved back) has the playlist scanned again by the request's next step.
fn look_for_returns(shared: &Shared, s: &Session, settings: &Settings) -> Result<(), ApiError> {
    let forgotten = with_playlist(shared, s, settings, Refresh::No, |p| Ok(p.forgotten.clone()))?;
    let back: Vec<PathBuf> = forgotten.into_iter().filter(|path| path.symlink_metadata().is_ok()).collect();
    if !back.is_empty() {
        with_playlist(shared, s, settings, Refresh::No, |p| {
            p.forgotten.retain(|path| !back.contains(path));
            p.rescan = true;
            Ok(())
        })?;
    }
    Ok(())
}

/// Whether another program deleted or moved `path` out of the session's
/// folder that held it, which is still there: one whose drive was
/// unplugged, or whose share is down, has not lost its files.  Of folders in
/// each other, any may be a drive of its own.
fn left_folder(s: &Session, path: &Path) -> bool {
    let mut holding = s.source.holding(path, true).peekable();
    holding.peek().is_some() && ops::gone(path) && holding.all(|root| root.is_dir())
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
    use crate::media::format::ALL_CATEGORIES;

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
    fn a_big_conversion_waits_for_its_turn_without_a_slot() {
        let _serial = crate::media::turn::Serial::new();
        let dir = tempfile::tempdir().unwrap();
        // The window decodes a big photo.
        let held = BigTurn::take();
        // As many big conversions as there are slots wait for the turn.
        let big: Vec<_> = (0..CONVERSIONS)
            .map(|i| {
                let path = crate::media::still::tests::big_header(dir.path(), &format!("{i}.jxl"));
                std::thread::spawn(move || convert(&path, Format::Jxl, 0, (None, None)).is_err())
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        // A small picture converts meanwhile.
        let small = dir.path().join("small.tiff");
        image::RgbImage::new(8, 8).save(&small).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(convert(&small, Format::Tiff, 0, (None, None)).map(|c| c.map(|(_, ctype)| ctype))));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Ok(Some("image/jpeg"))));
        drop(held);
        for b in big {
            assert!(b.join().unwrap(), "their files are cut short");
        }
    }

    /// A line of big conversions `waiting`: (client, ticket).
    fn line(waiting: &[(Client, u64)]) -> Line {
        let waiting = waiting.iter().map(|&(client, ticket)| Waiting { client, ticket, passed: 0 }).collect();
        Line { next: 0, waiting, fetching: false, given: None, served: VecDeque::new() }
    }

    #[test]
    fn the_newest_picture_goes_first_and_clients_take_turns() {
        let (a, b) = ((Some(IpAddr::from([10, 0, 0, 1])), None), (Some(IpAddr::from([10, 0, 0, 2])), None));
        let mut line = line(&[(a, 0), (b, 1), (a, 2)]);
        // Neither had the turn: the one that came first, and of it the
        // picture asked for last.
        assert_eq!(line.next_up(), Some(2));
        line.leave(a, 2, true);
        assert_eq!(line.next_up(), Some(1), "then the other");
        line.leave(b, 1, true);
        line.waiting.extend([(b, 3), (a, 4), (b, 5)].map(|(client, ticket)| Waiting { client, ticket, passed: 0 }));
        assert_eq!(line.next_up(), Some(4), "a had it longer ago");
        // A page wants the slide on screen and one neighbour: an older
        // picture with two newer behind it is one it moved on from.
        assert!(!line.superseded(b, 3));
        line.waiting.push(Waiting { client: b, ticket: 6, passed: 0 });
        assert!(line.superseded(b, 3) && !line.superseded(b, 5) && !line.superseded(a, 0));
    }

    #[test]
    fn pages_on_one_address_are_told_apart() {
        // Two tabs on one phone: A waits for the photo on screen, B taps on.
        let ip = Some(IpAddr::from([192, 168, 1, 40]));
        let (a, b) = ((ip, Some(7)), (ip, Some(8)));
        let mut line = line(&[(a, 0), (b, 1), (b, 2), (b, 3)]);
        assert!(!line.superseded(a, 0), "B's pictures are not newer ones of A");
        assert!(line.superseded(b, 1));
        line.leave(b, 1, false);
        // B had the turn last: A's photo goes next, though B's are newer.
        line.served.push_back(b);
        assert_eq!(line.next_up(), Some(0));
    }

    #[test]
    fn a_picture_passed_over_twice_goes_next() {
        // A client asking for several pictures at once, without an id.
        let phone = (Some(IpAddr::from([192, 168, 1, 41])), None);
        let mut line = line(&[(phone, 0), (phone, 1)]);
        assert_eq!(line.next_up(), Some(1));
        line.leave(phone, 1, true);
        line.waiting.push(Waiting { client: phone, ticket: 2, passed: 0 });
        assert_eq!(line.next_up(), Some(2), "passed over once");
        line.leave(phone, 2, true);
        line.waiting.push(Waiting { client: phone, ticket: 3, passed: 0 });
        assert_eq!(line.next_up(), Some(0), "passed over twice: it goes before the newer");
        line.leave(phone, 0, true);
        assert_eq!(line.next_up(), Some(3));
    }

    #[test]
    fn a_conversion_is_kept_for_the_page_asking_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept.tiff");
        let picture = || image::RgbImage::new(8, 8).save_with_format(&path, image::ImageFormat::Tiff).unwrap();
        let page = (Some(IpAddr::from([192, 168, 1, 42])), Some(1));
        let kind = |c: Option<Converted>| c.map(|c| c.map(|(_, ctype)| ctype));
        picture();
        assert_eq!(kind(converted(&path, Format::Tiff, 0, "\"1\"", page, false)), Some(Ok("image/jpeg")));
        // Damaged since, under the same ETag: asked again, or asked why it
        // did not load, it is not decoded again.
        std::fs::write(&path, b"not a picture").unwrap();
        assert_eq!(kind(converted(&path, Format::Tiff, 0, "\"1\"", page, true)), Some(Ok("image/jpeg")));
        assert_eq!(kind(converted(&path, Format::Tiff, 0, "\"1\"", (None, None), false)), Some(Ok("image/jpeg")), "another page");
        // A failure answers only the page asking why: asked for again, the
        // picture is tried again.
        assert!(matches!(converted(&path, Format::Tiff, 0, "\"2\"", page, false), Some(Err(_))));
        picture();
        assert!(matches!(converted(&path, Format::Tiff, 0, "\"2\"", page, true), Some(Err(_))));
        assert_eq!(kind(converted(&path, Format::Tiff, 0, "\"2\"", page, false)), Some(Ok("image/jpeg")));
    }

    #[test]
    fn only_converted_pictures_name_the_page() {
        // The page's id makes a picture's address its own, which the
        // browser's cache cannot share with another page.
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.tiff"]);
        let id = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name" });
        call(info, &shared, id.clone());
        let converted = |i: usize| {
            let mut args = id.clone();
            args["i"] = json!(i);
            args["v"] = settled_version(&shared, &id);
            call(item, &shared, args).1["converted"].clone()
        };
        assert_eq!([converted(0), converted(1)], [json!(false), json!(true)]);
    }

    #[test]
    fn a_picture_another_page_is_converting_is_not_converted_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twice.tiff");
        std::fs::write(&path, b"not a picture").unwrap();
        // Another page's conversion of it is under way.
        let other = Converting::start(&path, "\"1\"");
        let (tx, rx) = std::sync::mpsc::channel();
        let asked = path.clone();
        let page = (Some(IpAddr::from([192, 168, 1, 43])), Some(2));
        std::thread::spawn(move || tx.send(converted(&asked, Format::Tiff, 0, "\"1\"", page, false).map(|c| c.map(|(_, ctype)| ctype))));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "it waits for that conversion");
        // That one is kept as it ends: this page gets it, without a decode,
        // which would fail.
        lock(&KEPT_CONVERSIONS).push_back((path.clone(), "\"1\"".to_owned(), Ok((Arc::from(&b"jpeg"[..]), "image/jpeg"))));
        drop(other);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Some(Ok("image/jpeg"))));
        // A conversion of the file as it was, or of another file, does not
        // hold one up.
        let _other = Converting::start(&path, "\"1\"");
        let elsewhere = dir.path().join("other.tiff");
        image::RgbImage::new(8, 8).save(&elsewhere).unwrap();
        assert_eq!(converted(&elsewhere, Format::Tiff, 0, "\"1\"", page, false).map(|c| c.map(|(_, ctype)| ctype)), Some(Ok("image/jpeg")));
        assert!(matches!(converted(&path, Format::Tiff, 0, "\"2\"", page, false), Some(Err(_))));
    }

    #[test]
    fn a_page_that_moved_on_gives_up_the_turn() {
        let _serial = crate::media::turn::Serial::new();
        let dir = tempfile::tempdir().unwrap();
        let held = BigTurn::take();
        // A phone on the first of four big photos taps on to the fourth: it
        // asks for each in turn while the window decodes.
        let phone = (Some(IpAddr::from([192, 168, 1, 30])), None);
        let (tx, rx) = std::sync::mpsc::channel();
        for k in 0..4 {
            let path = crate::media::still::tests::big_header(dir.path(), &format!("{k}.jxl"));
            let tx = tx.clone();
            std::thread::spawn(move || tx.send((k, convert(&path, Format::Jxl, 0, phone).map(|c| c.is_some()))));
            std::thread::sleep(Duration::from_millis(100));
        }
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The second gives up as soon as the fourth comes, without the turn;
        // the first waits for this process's turn.
        assert_eq!(next(), (1, Ok(false)));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "the others wait for the turn");
        drop(held);
        // The turn goes to the fourth, the photo on screen, then to the
        // third, its neighbour; the first gives up without decoding (a
        // decode would fail: the files are cut short).
        let mut rest = [next(), next(), next()];
        rest.sort_by_key(|&(k, _)| k);
        assert_eq!(rest.map(|(k, r)| (k, r.ok())), [(0, Some(false)), (2, None), (3, None)]);
    }

    #[test]
    fn the_turn_goes_to_the_picture_on_screen_first() {
        let _serial = crate::media::turn::Serial::new();
        let held = BigTurn::take();
        let phone = (Some(IpAddr::from([192, 168, 1, 31])), None);
        let turns = Arc::new(Mutex::new(Vec::new()));
        let waiting: Vec<_> = (0..4)
            .map(|k| {
                let turns = turns.clone();
                let t = std::thread::spawn(move || {
                    let turn = big_turn(phone);
                    lock(&turns).push((k, turn.is_some()));
                    std::thread::sleep(Duration::from_millis(50));
                });
                std::thread::sleep(Duration::from_millis(100));
                t
            })
            .collect();
        drop(held);
        for t in waiting {
            t.join().unwrap();
        }
        let turns = lock(&turns);
        let had = |yes: bool| turns.iter().filter(|t| t.1 == yes).map(|t| t.0).collect::<Vec<_>>();
        assert_eq!(had(true), [3, 2]);
        assert_eq!(had(false).len(), 2);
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
    fn tokens_and_ids() {
        assert!(same_token("abc", "abc"));
        assert!(!same_token("abd", "abc"));
        assert!(!same_token("", ""));
        assert!(valid_token("a-Z_0.~"));
        assert!(!valid_token("a b"));
        let p = Path::new("/photos/été 2024");
        assert_eq!(decode_id(&encode_id(&p.into())).ok(), Some(Roots::from(p).key()));
        assert!(decode_id("%%%").is_err());
        let q = Args::from_query("id=a%20b+c&i=7");
        assert_eq!(q.str("id"), Some("a b c"));
        assert_eq!(q.index().ok(), Some(7));
        assert_eq!(Args::from_query("g=1f&f=3").file().ok(), Some((0x1f, 3)));
        assert!(Args::from_query("g=zz&f=3").file().is_err());
        assert!(Args::from_query("g=1f").file().is_err());
    }

    #[test]
    fn page_gets_its_settings() {
        let (open, close) = CONFIG_SLOT.split_once("{}").unwrap();
        let start = PAGE.find(open).expect("the config slot") + open.len();
        let end = start + PAGE[start..].find(close).unwrap();
        let config: Value = serde_json::from_str(&PAGE[start..end]).unwrap();
        assert_eq!(config["duration_stops"], json!(store::DURATION_STOPS));
        assert_eq!(config["max_duration"], json!(store::MAX_DURATION));
        assert_eq!(config["undo_depth"], json!(UNDO_DEPTH));
    }

    /// A playlist of `paths`, as build `generation`.
    fn listed(paths: &[&str], generation: u64) -> Playlist {
        use crate::collection::Msg;
        let mut coll = Collection::for_list(Sort::Native, 0);
        coll.apply(Msg::Paths { first_seq: 0, paths: paths.iter().map(|p| (p.to_string(), 0)).collect() });
        coll.apply(Msg::Done);
        Playlist {
            kind: SourceKind::List,
            mask: ALL_CATEGORIES,
            coll,
            start: None,
            stamp: None,
            built: Instant::now(),
            generation,
            changes: 0,
            settled: 0,
            holds: HashMap::new(),
            rebuilding: false,
            rescan: false,
            forgotten: Vec::new(),
        }
    }

    fn names(p: &Playlist) -> Vec<&str> {
        (0..p.total()).map(|k| p.coll.name(p.coll.at_rank(k, p.mask).unwrap())).collect()
    }

    fn deleted(sl: &Slide, (generation, id): (u64, u32)) -> Deleted {
        Deleted { undo: 1, key: (String::new(), SourceKind::List, Sort::Native, 0, false, 0), id, path: sl.path.clone(), generation }
    }

    #[test]
    fn files_outlive_deletes_but_not_builds() {
        let mut p = listed(&["/m/a.jpg", "/m/b.mp4", "/m/c.jpg"], 7);
        let video = p.at(1, None).ok().unwrap();
        let first = p.take(0, &p.version()).ok().unwrap();
        p.finish_delete(&first, true);
        // The video moved from position 1 to 0, but its address still holds.
        assert_eq!(p.file(7, video.id).ok().map(|(path, _)| path), Some(PathBuf::from("/m/b.mp4")));
        // The deleted file's own address makes the page reload, as one of
        // another build does.
        assert_eq!(p.file(7, first.id).err().map(|e| e.0), Some(409));
        assert_eq!(p.file(7, 999).err().map(|e| e.0), Some(409));
        assert_eq!(p.file(8, video.id).err().map(|e| e.0), Some(409));
    }

    #[test]
    fn a_delete_takes_its_slide_at_once() {
        let mut p = listed(&["/m/a.jpg", "/m/b.jpg"], 7);
        let v = p.version();
        let sl = p.take(0, &v).ok().unwrap();
        // A second tap, or another phone, with the same version: refused,
        // rather than trashing what now sits at that position.
        assert_eq!(p.take(0, &v).err().map(|e| e.0), Some(409));
        assert_eq!(names(&p), ["b.jpg"]);
        // The trash refused it: it is back, under a new version.
        p.finish_delete(&sl, false);
        assert_eq!(names(&p), ["a.jpg", "b.jpg"]);
        assert_ne!(p.version(), v);
    }

    #[test]
    fn deletes_and_undos_follow_a_rescan() {
        let mut old = listed(&["/m/a.jpg", "/m/b.jpg", "/m/c.jpg"], 1);
        let sl = old.take(1, &old.version()).ok().unwrap();
        // A rescan that read the folder before the file left was swapped in
        // while it went to the trash: the file is found there by path.
        let mut fresh = listed(&["/m/a.jpg", "/m/b.jpg", "/m/c.jpg"], 2);
        let left = fresh.finish_delete(&sl, true);
        assert_eq!(names(&fresh), ["a.jpg", "c.jpg"]);
        assert_eq!(left.0, 2);
        // Undo puts it back into the build it left.
        assert_eq!(fresh.finish_undo(&deleted(&sl, left)), Some(1));
        assert_eq!(names(&fresh), ["a.jpg", "b.jpg", "c.jpg"]);
        // A build whose scan missed it while it was in the trash: the next
        // open scans again.
        let mut later = listed(&["/m/a.jpg", "/m/c.jpg"], 3);
        assert!(!later.stale(Refresh::Changed, None));
        assert_eq!(later.finish_undo(&deleted(&sl, left)), None);
        assert!(later.stale(Refresh::Changed, None));
    }

    #[test]
    fn rescans_keep_what_they_would_lose() {
        let rescan = |old: Playlist, files: &[&str], since: (u64, u32, u32)| {
            let fresh = listed(files, 2);
            let listing = fresh.listing();
            let mut slot = Some(old);
            adopt(&mut slot, Ok((fresh, listing)), since);
            slot.map(|p| (p.generation, p.rebuilding))
        };
        let old = || {
            let mut p = listed(&["/m/a.jpg", "/m/b.jpg"], 1);
            p.rebuilding = true;
            p
        };
        // Nothing new: the old build stays, so clients keep their URLs.
        assert_eq!(rescan(old(), &["/m/a.jpg", "/m/b.jpg"], (1, 0, 0)), Some((1, false)));
        // Something new, or the same files in another order: swapped in,
        // still looking for the files the old one took out as gone.
        assert_eq!(rescan(old(), &["/m/a.jpg", "/m/b.jpg", "/m/c.jpg"], (1, 0, 0)), Some((2, false)));
        let mut slot = Some(old());
        slot.as_mut().unwrap().gone(PathBuf::from("/m/z.jpg"));
        let fresh = listed(&["/m/a.jpg"], 2);
        let listing = fresh.listing();
        adopt(&mut slot, Ok((fresh, listing)), (1, 0, 0));
        assert_eq!(slot.map(|p| (p.generation, p.forgotten)), Some((2, vec![PathBuf::from("/m/z.jpg")])));
        assert_eq!(rescan(old(), &["/m/b.jpg", "/m/a.jpg"], (1, 0, 0)), Some((2, false)));
        // A delete landed during the scan: kept, to be scanned again.
        let mut changed = old();
        let sl = changed.take(0, &changed.version()).ok().unwrap();
        changed.finish_delete(&sl, true);
        assert_eq!(rescan(changed, &["/m/a.jpg", "/m/b.jpg"], (1, 0, 0)), Some((1, false)));
        // Built again meanwhile: that build is as new.
        assert_eq!(rescan(listed(&["/m/a.jpg"], 9), &["/m/a.jpg", "/m/b.jpg"], (1, 0, 0)), Some((9, false)));
        // The source is gone: dropped, so the next request says why.
        let mut slot = Some(old());
        adopt(&mut slot, Err(api(404, "gone")), (1, 0, 0));
        assert!(slot.is_none());
    }

    #[test]
    fn a_failed_undo_keeps_its_place() {
        let sl = listed(&["/m/a.jpg"], 1).at(0, None).ok().unwrap();
        let kept = Mutex::new(VecDeque::new());
        for undo in 1..=UNDO_DEPTH as u64 + 1 {
            remember(&kept, Deleted { undo, ..deleted(&sl, (1, 0)) });
        }
        let undos = || lock(&kept).iter().map(|d| d.undo).collect::<Vec<_>>();
        let all = undos();
        assert_eq!((all[0], all.len()), (2, UNDO_DEPTH));
        // Taken out to be undone, a delete meanwhile, the undo failed and
        // put back: where it was, so the deletes after it still come first.
        let taken = lock(&kept).remove(4).unwrap();
        remember(&kept, Deleted { undo: 99, ..deleted(&sl, (1, 0)) });
        remember(&kept, taken);
        assert_eq!(undos(), [&all[1..], &[99]].concat());
    }

    /// A server whose one slideshow is `files`, in name order, in a folder
    /// of `dir`; and that folder.
    fn serving(dir: &Path, files: &[&str]) -> (Shared, PathBuf) {
        let photos = dir.join("photos");
        std::fs::create_dir(&photos).unwrap();
        for f in files {
            std::fs::write(photos.join(f), b"picture").unwrap();
        }
        let store = Store::new(dir.join("cfg").join("state.json"));
        store.edit(|st| st.upsert(Session::new(photos.clone(), SourceKind::Folder, Sort::Name, 5.0, false)));
        (Shared::new(store, String::new(), None), photos)
    }

    /// The status and body of a GET for `path` on `port` of this computer.
    fn get(port: u16, path: &str) -> (u16, String) {
        use std::io::Write as _;
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(c, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let mut all = String::new();
        c.read_to_string(&mut all).unwrap();
        let (head, body) = all.split_once("\r\n\r\n").unwrap();
        (head.split(' ').nth(1).unwrap().parse().unwrap(), body.to_owned())
    }

    #[test]
    fn the_window_turns_the_phone_view_on_and_off() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg"]);
        let other = Session::new(dir.path().join("other"), SourceKind::Folder, Sort::Name, 5.0, false);
        shared.store.edit(|st| st.upsert(other));
        // The first port is taken: the next free one serves.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let first = taken.local_addr().unwrap().port();
        let view = PhoneView::start_on(shared.store.clone(), "127.0.0.1", first..first.saturating_add(50)).unwrap();
        assert_ne!(view.port, first);
        assert!(view.is_on() && !view.failed());

        let since = Instant::now();
        view.turn_on(Some((photos.clone().into(), Sort::Name)));
        // Strangers do not count as a phone that came.
        assert_eq!(get(view.port, "/api/recents").0, 403);
        assert!(view.asked().is_none() && view.devices().is_empty());
        let token = |view: &PhoneView| view.shared.token();
        let list = format!("/api/recents?k={}", token(&view));
        let playing = |port| {
            let (status, body) = get(port, &list);
            assert_eq!(status, 200);
            let v: Value = serde_json::from_str(&body).unwrap();
            let items = v["items"].as_array().unwrap().clone();
            assert_eq!(items.len(), 2);
            items.into_iter().filter(|i| i["play"] == true).map(|i| i["name"].clone()).collect::<Vec<_>>()
        };
        assert_eq!(playing(view.port), ["photos"]);
        assert_eq!(playing(view.port), ["photos"]);
        assert!(view.asked().is_some());
        // It takes over once it plays what was on screen, not again when it
        // only loads that again.
        let shows = |view: &PhoneView| view.devices()[0].playing.as_ref().map(|s| (s.name(), s.last_path.clone(), s.last_index, s.total));
        assert_eq!((view.devices().len(), shows(&view)), (1, None));
        assert!(!view.taken_over(since));
        let open = format!("/api/playlist?id={}&sort=name&k={}", encode_id(&photos.as_path().into()), token(&view));
        assert_eq!(get(view.port, &open).0, 200);
        assert_eq!(shows(&view), Some(("photos".into(), Some(photos.join("a.jpg")), Some(0), Some(1))));
        assert!(view.taken_over(since));
        let later = Instant::now();
        assert_eq!(get(view.port, &open).0, 200);
        assert!(view.taken_over(since) && !view.taken_over(later));
        // Also when it goes on to something else.
        assert_eq!(get(view.port, &list).0, 200);
        assert!(view.taken_over(since) && !view.taken_over(later));
        let page = format!("/?play&k={}", token(&view));
        assert_eq!(get(view.port, "/").0, 200);
        assert_eq!(get(view.port, "/?play&k=wrong").0, 200);
        assert_eq!(get(view.port, &format!("/?k={}", token(&view))).0, 200);
        assert!(!view.taken_over(later));
        // Opening the link counts at once: a big folder may take a while.
        assert_eq!(get(view.port, &page).0, 200);
        assert!(view.taken_over(later));
        assert_eq!(get(view.port, &open).0, 200);

        view.turn_off();
        assert!(!view.is_on() && !view.failed());
        assert_eq!(get(view.port, &list).0, 423);
        assert_eq!(get(view.port, "/api/recents").0, 403, "strangers learn nothing");
        // The page itself still loads, to say so.
        assert_eq!(get(view.port, &page).0, 200);

        // On again from the start screen: nothing to open by itself.  The
        // phone, which kept asking, still shows.
        view.turn_on(None);
        assert!(view.is_on());
        assert_eq!((view.devices().len(), shows(&view).is_some()), (1, true));
        assert_eq!(playing(view.port), [] as [&str; 0]);

        // A new link ends the old one, in another window too, and is kept
        // for the next start.
        let other = PhoneView::start_on(shared.store.clone(), "127.0.0.1", first..first.saturating_add(50)).unwrap();
        assert_eq!(get(other.port, &list).0, 200);
        let old = token(&view);
        let link = |t: &str| Link { url: banner::link("192.168.1.2", 8765, t) + "&play", network: String::new() };
        assert!(other.works(&link(&old)));
        view.new_link().unwrap();
        assert_ne!(token(&view), old);
        assert!(!view.taken_over(since), "whoever came is out");
        assert_eq!(token_from(&key_file(&view.shared.store)), token(&view));
        assert!(view.devices().is_empty());
        assert_eq!((get(view.port, &list).0, get(other.port, &list).0), (403, 403));
        // The other window's panel sees it too.
        assert!(!other.works(&link(&old)) && other.works(&link(&token(&view))));
        let list = format!("/api/recents?k={}", token(&view));
        assert_eq!((get(view.port, &list).0, get(other.port, &list).0), (200, 200));

        // One that cannot be kept is none: the old one would be back.
        let file = key_file(&view.shared.store);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(view.new_link().unwrap_err().contains("the old one still works"));
        assert_eq!((get(view.port, &list).0, view.devices().len()), (200, 1));
    }

    #[test]
    fn the_devices_are_told_apart() {
        let mut w = Window::default();
        let ip = |n: u8| Some(IpAddr::from([192, 168, 1, n]));
        w.plays((ip(1), "iPhone"), Some(Session::new("/a", SourceKind::Folder, Sort::Name, 5.0, true)));
        w.device((ip(2), "iPhone"));
        w.device((ip(1), "iPhone"));
        assert_eq!(w.devices.iter().map(|d| (d.address, d.playing.is_some())).collect::<Vec<_>>(), [(ip(1), true), (ip(2), false)]);
    }

    #[test]
    fn devices_are_named_after_their_browser() {
        for (agent, name) in [
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148 Safari/604.1", "iPhone"),
            ("Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 Chrome/131.0.0.0 Mobile Safari/537.36", "Android phone"),
            ("Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36", "Android tablet"),
            ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 Safari/605.1.15", "Mac or iPad"),
            ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0", "Windows PC"),
            ("", "Device"),
        ] {
            assert_eq!(device_name(agent), name);
        }
    }

    #[test]
    fn phones_delete_only_while_they_may() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg"]);
        shared.store.edit(|st| st.settings.phones_can_delete = false);
        let id = encode_id(&photos.as_path().into());
        let (status, info) = call(info, &shared, json!({ "id": id, "sort": "name" }));
        assert_eq!((status, &info["can_delete"]), (200, &json!(false)));
        let (status, no) = call(delete, &shared, json!({ "id": id, "sort": "name", "i": 0, "v": info["version"] }));
        assert_eq!((status, &no["error"]), (405, &json!(NO_DELETES)));
        assert!(photos.join("a.jpg").exists());
        shared.store.edit(|st| st.settings.phones_can_delete = true);
        let (_, saved) = call(save, &shared, json!({ "id": id, "sort": "name", "i": 0 }));
        assert_eq!(saved["can_delete"], true);
    }

    #[test]
    fn a_page_that_is_only_still_there_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg", "c.jpg"]);
        let id = encode_id(&photos.as_path().into());
        let (_, first) = call(save, &shared, json!({ "id": id, "sort": "name", "i": 1 }));
        // Watched further in the window, then something else.
        let other = Session::new(dir.path().join("other"), SourceKind::Folder, Sort::Name, 5.0, false);
        shared.store.edit(|st| {
            st.touch(&photos.as_path().into(), Sort::Name).unwrap().last_index = Some(2);
            st.upsert(other);
        });
        let before = shared.store.load().recents;
        let still = json!({ "id": id, "sort": "name", "i": 1, "still": true });
        let (status, answer) = call(save, &shared, still.clone());
        assert_eq!((status, &answer), (200, &first), "the same news");
        assert_eq!(shared.store.load().recents, before);
        // It shows at its own slide, for "Continue here".
        let Value::Object(still) = still else { unreachable!() };
        let (_, s) = save_position(&shared, &Args(still)).ok().unwrap();
        assert_eq!((s.last_path, s.last_index, s.total), (Some(photos.join("b.jpg")), Some(1), Some(3)));
    }

    fn info(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
        playlist_info(shared, args).map(|(reply, _)| reply)
    }

    fn save(shared: &Shared, args: &Args) -> Result<Reply, ApiError> {
        save_position(shared, args).map(|(reply, _)| reply)
    }

    /// An API call's status and JSON answer.
    fn call(api: fn(&Shared, &Args) -> Result<Reply, ApiError>, shared: &Shared, args: Value) -> (u16, Value) {
        let Value::Object(args) = args else { panic!("arguments are an object") };
        match api(shared, &Args(args)) {
            Ok(r) => {
                let status = r.status_code().0;
                (status, serde_json::from_reader(r.into_reader()).unwrap())
            }
            Err(ApiError(status, msg)) => (status, json!({ "error": msg })),
        }
    }

    #[test]
    fn a_file_already_gone_leaves_without_undo() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg", "c.jpg"]);
        let id = encode_id(&photos.as_path().into());
        let (_, before) = call(info, &shared, json!({ "id": id, "sort": "name" }));
        // Another program removed the files, here with their folder, so the
        // trash is not asked.
        std::fs::remove_dir_all(&photos).unwrap();
        let (status, gone) = call(delete, &shared, json!({ "id": id, "sort": "name", "i": 1, "v": before["version"] }));
        assert_eq!(status, 200, "{gone}");
        assert_eq!((&gone["gone"], &gone["undo"], &gone["total"], &gone["index"]), (&json!(true), &Value::Null, &json!(2), &json!(1)));
        assert_ne!(gone["version"], before["version"]);
        assert!(lock(&shared.deleted).is_empty(), "nothing to undo");
        // Out of the slideshow, so it is not shown on every loop.
        let (_, after) = call(info, &shared, json!({ "id": id, "sort": "name" }));
        assert_eq!((&after["total"], &after["version"]), (&json!(2), &gone["version"]));
    }

    #[test]
    fn a_save_keeps_the_file_on_screen() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg", "c.jpg", "d.jpg"]);
        let args = |more: Value| {
            let mut args = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name" });
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            args
        };
        let (_, before) = call(info, &shared, args(json!({})));
        // Another device deletes b.jpg.
        let (s, settings) = session(&shared, &Args(args(json!({})).as_object().unwrap().clone())).ok().unwrap();
        let v = before["version"].as_str().unwrap();
        with_playlist(&shared, &s, &settings, Refresh::No, |p| {
            let sl = p.take(1, v)?;
            p.finish_delete(&sl, true);
            Ok(())
        })
        .ok()
        .unwrap();
        // A page that has every slide asks for nothing that would tell it:
        // it shows c.jpg as the third slide still.  Its save keeps c.jpg,
        // now the second, and tells it that its numbering is behind.
        let (_, saved) = call(save, &shared, args(json!({ "i": 2, "at": photos.join("c.jpg") })));
        assert_eq!(saved["index"], json!(1));
        assert_ne!(saved["version"], before["version"]);
        let session =
            |st: &store::State| st.find(&photos.as_path().into(), Sort::Name).map(|s| (s.last_path.clone(), s.last_index, s.total));
        assert_eq!(session(&shared.store.load()), Some((Some(photos.join("c.jpg")), Some(1), Some(3))));
        // For a file no longer listed, the one after it stands in; with none
        // named, the position does.
        for (at, stands_in, i) in [(Some(photos.join("b.jpg")), "c.jpg", 1), (None, "d.jpg", 2)] {
            let (_, saved) = call(save, &shared, args(json!({ "i": 2, "at": at })));
            assert_eq!(saved["index"], json!(i));
            assert_eq!(session(&shared.store.load()), Some((Some(photos.join(stands_in)), Some(i), Some(3))));
        }
    }

    /// The playlist's version, once a rescan begun meanwhile is in.
    fn settled_version(shared: &Shared, args: &Value) -> Value {
        let (s, settings) = session(shared, &Args(args.as_object().unwrap().clone())).ok().unwrap();
        for _ in 0..500 {
            let (busy, version) = with_playlist(shared, &s, &settings, Refresh::No, |p| Ok((p.rebuilding, p.version()))).ok().unwrap();
            if !busy {
                return json!(version);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the rescan did not finish");
    }

    #[test]
    fn files_gone_elsewhere_leave_before_a_page_shows_them() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg", "f.jpg"];
        let (shared, photos) = serving(dir.path(), &files);
        let id = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name" });
        let with = |more: Value| {
            let mut args = id.clone();
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            args
        };
        let (_, before) = call(info, &shared, id.clone());
        // The window trashes d.jpg, and a file manager renames c.jpg, while a
        // page that has every slide shows b.jpg.
        std::fs::remove_file(photos.join("d.jpg")).unwrap();
        std::fs::rename(photos.join("c.jpg"), photos.join("z.jpg")).unwrap();
        let (_, saved) = call(save, &shared, with(json!({ "i": 1, "at": photos.join("b.jpg") })));
        assert_ne!(saved["version"], before["version"], "the page reloads");
        assert_eq!((&saved["index"], &saved["total"]), (&json!(1), &json!(4)));
        // The next save scans the folder again, for the new name.
        call(save, &shared, with(json!({ "i": 1, "at": photos.join("b.jpg") })));
        let (_, now) = call(info, &shared, with(json!({ "v": settled_version(&shared, &id) })));
        assert_eq!(now["total"], json!(5));
        // A page that showed d.jpg from its cache saves the one after it,
        // never the one in the trash.
        call(save, &shared, with(json!({ "i": 3, "at": photos.join("d.jpg") })));
        let last = shared.store.load().find(&photos.as_path().into(), Sort::Name).and_then(|s| s.last_path.clone());
        assert_eq!(last, Some(photos.join("e.jpg")));
        // One the page asks for makes it reload.
        std::fs::remove_file(photos.join("e.jpg")).unwrap();
        let v = settled_version(&shared, &id);
        assert_eq!(call(item, &shared, with(json!({ "i": 2, "v": v }))).0, 409);
        let (_, f) = call(item, &shared, with(json!({ "i": 2, "v": settled_version(&shared, &id) })));
        assert_eq!(f["name"], json!("f.jpg"));
        // So does one it loads (as `media` finds it gone), and its address
        // then makes the page reload too.
        std::fs::remove_file(photos.join("f.jpg")).unwrap();
        let (s, settings) = session(&shared, &Args(id.as_object().unwrap().clone())).ok().unwrap();
        let (g, f) = (u64::from_str_radix(f["g"].as_str().unwrap(), 16).unwrap(), f["f"].as_u64().unwrap() as u32);
        let file = |p: &mut Playlist| p.file(g, f).map(|(path, _)| path);
        let left = with_playlist(&shared, &s, &settings, Refresh::No, |p| Ok(left_folder(&s, &file(p)?) && p.forget(g, f)));
        assert_eq!(left.ok(), Some(true));
        assert_eq!(with_playlist(&shared, &s, &settings, Refresh::No, |p| file(p)).err().map(|e| e.0), Some(409));
    }

    #[test]
    fn a_list_keeps_its_missing_files_and_follows_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg", "c.jpg"]);
        let list = dir.path().join("list.txt");
        let write = |names: &[&str], at: SystemTime| {
            std::fs::write(&list, names.iter().map(|n| format!("{}\n", photos.join(n).display())).collect::<String>()).unwrap();
            File::options().write(true).open(&list).unwrap().set_modified(at).unwrap();
        };
        let then = SystemTime::now() - Duration::from_secs(60);
        write(&["a.jpg", "b.jpg", "c.jpg"], then);
        shared.store.edit(|st| st.upsert(Session::new(list.clone(), SourceKind::List, Sort::Native, 5.0, false)));
        let id = json!({ "id": encode_id(&list.as_path().into()), "sort": "native" });
        let with = |i: u64| {
            let mut args = id.clone();
            args.as_object_mut().unwrap().insert("i".into(), json!(i));
            args
        };
        let (_, before) = call(info, &shared, id.clone());
        // A missing file stays in its place, as in the window.
        std::fs::remove_file(photos.join("b.jpg")).unwrap();
        let (_, saved) = call(save, &shared, with(0));
        assert_eq!((&saved["version"], &saved["total"]), (&before["version"], &json!(3)));
        let mut at_b = with(1);
        at_b["v"] = before["version"].clone();
        let (status, missing) = call(item, &shared, at_b);
        assert_eq!((status, &missing["exists"]), (200, &json!(false)));
        // The list written again: a playing page's next save scans it.
        write(&["c.jpg", "a.jpg"], SystemTime::now());
        call(save, &shared, with(0));
        let v = settled_version(&shared, &id);
        assert_ne!(v, before["version"]);
        let (_, now) = call(info, &shared, id.clone());
        assert_eq!((&now["total"], &now["version"]), (&json!(2), &v));
    }

    #[test]
    fn documents_have_pages() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.pdf", "c.pdf"]);
        let path = photos.join("b.pdf");
        std::fs::write(&path, pdf::tests::document(&[(40, 20), (20, 40)])).unwrap();
        let with = |more: Value| {
            let mut args = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name" });
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            args
        };
        // One that does not open has a page, which says why.
        for (i, pages) in [(0, 1), (1, 2), (2, 1)] {
            let (_, it) = call(item, &shared, with(json!({ "i": i })));
            assert_eq!((&it["pages"], &it["converted"]), (&json!(pages), &json!(i > 0)));
        }
        let size = |page: u32| {
            let etag = format!("\"{page}\"");
            let (body, ctype) = converted(&path, Format::Pdf, page, &etag, (None, None), false).unwrap().unwrap();
            assert_eq!(ctype, "image/jpeg");
            let px = image::load_from_memory(&body).unwrap();
            px.width().cmp(&px.height())
        };
        assert_eq!([size(0), size(1)], [std::cmp::Ordering::Greater, std::cmp::Ordering::Less]);

        // The page on screen is kept, for this file only.
        call(save, &shared, with(json!({ "i": 1, "at": path, "page": 1 })));
        let place = |args: Value| {
            let (_, p) = call(info, &shared, args);
            (p["index"].clone(), p["page"].clone())
        };
        assert_eq!(place(with(json!({}))), (json!(1), json!(1)));
        assert_eq!(place(with(json!({ "i": 0, "at": path, "page": 1 }))), (json!(1), json!(1)));
        // Gone, it leaves; the one in its place starts at its first page.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(call(item, &shared, with(json!({ "i": 1 }))).0, 409);
        assert_eq!(place(with(json!({ "i": 1, "at": path, "page": 1 }))), (json!(1), json!(0)));
        call(save, &shared, with(json!({ "i": 0, "at": photos.join("a.jpg") })));
        assert_eq!(shared.store.load().recents[0].last_page, 0);
    }

    #[test]
    fn a_folder_that_is_not_there_keeps_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg"]);
        let args = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name", "i": 0 });
        let (_, before) = call(info, &shared, args.clone());
        // Its drive unplugged, say: the files are not gone from it.
        std::fs::rename(&photos, dir.path().join("away")).unwrap();
        let (_, saved) = call(save, &shared, args);
        assert_eq!((&saved["version"], &saved["total"]), (&before["version"], &json!(2)));
    }

    /// An id is only compared, however much it holds.
    #[test]
    fn an_id_of_very_many_folders_is_turned_down_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, _) = serving(dir.path(), &["a.jpg"]);
        let many: Vec<String> = (0..150_000).map(|n| n.to_string()).collect();
        let start = Instant::now();
        assert_eq!(call(info, &shared, json!({ "id": URL_SAFE_NO_PAD.encode(many.join("\0")), "sort": "name" })).0, 410);
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    }

    /// A folder in another may be a drive of its own: unplugged, it takes
    /// its files along, though the other is still there.
    #[test]
    fn files_of_an_unplugged_folder_in_another_are_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let usb = dir.path().join("usb");
        std::fs::create_dir(&usb).unwrap();
        let s = Session::new(Roots::from(dir.path()).with([usb.clone()]), SourceKind::Folder, Sort::Name, 5.0, true);
        assert!(left_folder(&s, &usb.join("a.jpg")) && left_folder(&s, &dir.path().join("b.jpg")));
        std::fs::remove_dir(&usb).unwrap();
        assert!(!left_folder(&s, &usb.join("a.jpg")) && left_folder(&s, &dir.path().join("b.jpg")));
        assert!(!left_folder(&s, Path::new("/elsewhere/c.jpg")));
    }

    #[test]
    fn several_folders_play_as_one_slideshow() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg"]);
        let camera = dir.path().join("camera");
        std::fs::create_dir(&camera).unwrap();
        std::fs::write(camera.join("c.jpg"), b"picture").unwrap();
        let both = Roots::from(photos.clone()).with([camera.clone()]);
        shared.store.edit(|st| st.upsert(Session::new(both.clone(), SourceKind::Folder, Sort::Name, 5.0, false)));
        let row = || call(|s, _| recents(s), &shared, json!({})).1["items"][0].clone();
        let paths = json!([camera.to_string_lossy(), photos.to_string_lossy()]);
        assert_eq!((&row()["name"], &row()["paths"], &row()["details"]), (&json!("camera + photos"), &paths, &paths));
        assert_eq!(row()["id"], json!(encode_id(&both)));

        let args = |i: usize| json!({ "id": encode_id(&both), "sort": "name", "i": i });
        let (_, open) = call(info, &shared, args(0));
        assert_eq!((&open["total"], &open["note"]), (&json!(3), &Value::Null));
        // Its drive unplugged while it plays: its file is not gone.
        std::fs::rename(&camera, dir.path().join("away")).unwrap();
        let (_, saved) = call(save, &shared, args(0));
        assert_eq!((&saved["version"], &saved["total"]), (&open["version"], &json!(3)));
        // Opened again, the other plays and the page says so.
        *lock(&shared.playlists) = VecDeque::new();
        let (_, open) = call(info, &shared, args(0));
        assert_eq!((&open["total"], &open["note"]), (&json!(2), &json!("Can't find camera. Playing the rest.")));
        assert_eq!(row()["exists"], json!(true));
        assert_eq!(row()["details"], json!([format!("{} (not found)", camera.display()), photos.to_string_lossy()]));
        // Connected again, the next open has it: no wait for a rescan.
        std::fs::rename(dir.path().join("away"), &camera).unwrap();
        let (_, open) = call(info, &shared, args(0));
        assert_eq!((&open["total"], &open["note"]), (&json!(3), &Value::Null));
        // Its folders changed in the window: the page plays on with those.
        let phone = Roots::from(photos.clone()).with([dir.path().join("phone")]);
        lock(&shared.window).play = Some((both.clone(), Sort::Name));
        shared.store.edit(|st| st.change_folders(&both, Session::new(phone.clone(), SourceKind::Folder, Sort::Name, 5.0, false)));
        assert_eq!(call(save, &shared, args(0)).0, 410);
        lock(&shared.window).changed(&both, &phone);
        let (status, saved) = call(save, &shared, args(0));
        assert!(status == 200 && saved["version"] != open["version"]);
        assert_eq!((&row()["id"], &row()["play"]), (&json!(encode_id(&phone)), &json!(true)));
        lock(&shared.window).changed(&phone, &both);
        shared.store.edit(|st| st.change_folders(&phone, Session::new(both.clone(), SourceKind::Folder, Sort::Name, 5.0, false)));
        assert_eq!(call(info, &shared, args(0)).1["id"], json!(encode_id(&both)));
        // Opened again and changed to others than the first time.
        let mut w = Window::default();
        let other = Roots::from(camera.clone());
        w.changed(&both, &phone);
        w.changed(&both, &other);
        assert_eq!((w.now(both.key()), w.now(phone.key())), (other.key(), phone.key()));
        // Without any, it does not open, and its row says so.
        for folder in [&camera, &photos] {
            std::fs::rename(folder, folder.with_extension("away")).unwrap();
        }
        *lock(&shared.playlists) = VecDeque::new();
        let (status, why) = call(info, &shared, args(0));
        assert!(status == 404 && !why.to_string().contains("\\u0000"), "{why}");
        assert_eq!(row()["exists"], json!(false));
    }

    #[test]
    fn a_save_that_changes_nothing_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg"]);
        let args = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name", "i": 1 });
        let written = || std::fs::metadata(shared.store.path()).unwrap().modified().unwrap();
        call(save, &shared, args.clone());
        // Saved a minute ago, as the clock counts seconds.
        shared.store.edit(|st| st.recents[0].last_used -= 60);
        let first = written();
        std::thread::sleep(Duration::from_millis(20));
        let (_, again) = call(save, &shared, args.clone());
        assert_eq!((written(), &again["ok"]), (first, &json!(true)));
        // Another slideshow watched meanwhile: the same save makes this one
        // the most recent again, once.
        shared.store.edit(|st| st.upsert(Session::new(dir.path().join("other"), SourceKind::Folder, Sort::Name, 5.0, false)));
        let other = written();
        std::thread::sleep(Duration::from_millis(20));
        call(save, &shared, args.clone());
        assert_ne!(written(), other);
        assert!(shared.store.load().recents[0].same_as(&photos.as_path().into(), Sort::Name));
        // The only file gone: the answer says so, with nothing to save.
        let (_, before) = call(info, &shared, args.clone());
        std::fs::remove_file(photos.join("a.jpg")).unwrap();
        std::fs::remove_file(photos.join("b.jpg")).unwrap();
        let (status, empty) = call(save, &shared, args);
        assert_eq!((status, &empty["total"]), (200, &json!(0)));
        assert_ne!(empty["version"], before["version"]);
    }

    #[test]
    fn the_latest_files_gone_are_looked_for() {
        let mut p = listed(&["/m/a.jpg"], 1);
        for k in 0..=FORGOTTEN {
            p.gone(PathBuf::from(format!("/m/{k}.jpg")));
        }
        p.gone(PathBuf::from(format!("/m/{FORGOTTEN}.jpg")));
        assert_eq!(p.forgotten.len(), FORGOTTEN);
        assert_eq!(p.forgotten.first(), Some(&PathBuf::from("/m/1.jpg")), "the oldest dropped");
        assert_eq!(p.forgotten.last(), Some(&PathBuf::from(format!("/m/{FORGOTTEN}.jpg"))), "each once");
    }

    #[test]
    fn a_file_gone_elsewhere_comes_back_when_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, photos) = serving(dir.path(), &["a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg", "f.jpg"]);
        let id = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name" });
        let at_b = json!({ "id": encode_id(&photos.as_path().into()), "sort": "name", "i": 1, "at": photos.join("b.jpg") });
        let trash = dir.path().join("trash");
        std::fs::create_dir(&trash).unwrap();
        let total = || {
            let v = settled_version(&shared, &id);
            let (_, now) = call(info, &shared, id.clone());
            assert_eq!(now["version"], v);
            now["total"].clone()
        };
        call(info, &shared, id.clone());
        // The window trashes d.jpg while a page shows b.jpg: the page's next
        // save takes it out, and the one after scans the folder again.
        std::fs::rename(photos.join("d.jpg"), trash.join("d.jpg")).unwrap();
        call(save, &shared, at_b.clone());
        call(save, &shared, at_b.clone());
        assert_eq!(total(), json!(5));
        // Its Ctrl+Z puts it back: the next save brings it back.
        let before = settled_version(&shared, &id);
        std::fs::rename(trash.join("d.jpg"), photos.join("d.jpg")).unwrap();
        call(save, &shared, at_b.clone());
        assert_eq!(total(), json!(6));
        let (_, saved) = call(save, &shared, at_b.clone());
        assert_ne!(saved["version"], before, "the page reloads");
        // So does an open, with no page playing.
        std::fs::rename(photos.join("e.jpg"), trash.join("e.jpg")).unwrap();
        call(save, &shared, at_b.clone());
        call(save, &shared, at_b.clone());
        assert_eq!(total(), json!(5));
        std::fs::rename(trash.join("e.jpg"), photos.join("e.jpg")).unwrap();
        call(info, &shared, id.clone());
        assert_eq!(total(), json!(6));
        // And a file this server found gone when asked to delete it.
        let (_, before) = call(info, &shared, id.clone());
        std::fs::rename(photos.join("c.jpg"), trash.join("c.jpg")).unwrap();
        let (_, gone) =
            call(delete, &shared, json!({ "id": encode_id(&photos.as_path().into()), "sort": "name", "i": 2, "v": before["version"] }));
        assert_eq!((&gone["gone"], &gone["total"]), (&json!(true), &json!(5)));
        std::fs::rename(trash.join("c.jpg"), photos.join("c.jpg")).unwrap();
        call(save, &shared, at_b);
        assert_eq!(total(), json!(6));
    }

    #[test]
    fn a_rescan_begun_while_a_file_goes_to_the_trash_is_dropped() {
        let mut p = listed(&["/m/a.jpg", "/m/b.jpg"], 1);
        let sl = p.take(0, &p.version()).ok().unwrap();
        // Another client's open starts a rescan after the slide was taken,
        // and its scan reads the folder while the file is still there.
        p.rebuilding = true;
        let since = p.since();
        let fresh = listed(&["/m/a.jpg", "/m/b.jpg"], 2);
        let listing = fresh.listing();
        let version = p.version();
        p.finish_delete(&sl, true);
        // Finishing the delete moves nothing, so clients keep their version.
        assert_eq!(p.version(), version);
        let mut slot = Some(p);
        adopt(&mut slot, Ok((fresh, listing)), since);
        let kept = slot.unwrap();
        assert_eq!((kept.generation, kept.rebuilding), (1, false));
        assert_eq!(names(&kept), ["b.jpg"]);
    }
}
