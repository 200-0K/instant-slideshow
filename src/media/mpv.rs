//! libmpv, loaded when the first video comes up.
//!
//! Only what the viewer uses is bound: the client API (options, commands,
//! properties, events) and the OpenGL render API, which draws video frames
//! into a texture of ours.  Without libmpv the app still works; videos show
//! a message instead.
//!
//! Frames are drawn on the thread that runs the window, which libmpv calls
//! the render thread.  Only calls libmpv documents as safe there are bound:
//! commands and property changes are asynchronous.  A synchronous call can
//! wait on mpv while mpv waits for its frame to be drawn; it gives up after
//! 200 ms and drops the frame, which shows as stutter and black frames.

use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::anim::Wake;

type Handle = *mut c_void;
type RenderCtx = *mut c_void;

#[repr(C)]
struct RawEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct RawProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct RawEndFile {
    reason: c_int,
    error: c_int,
}

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct GlInitParams {
    get_proc_address: extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    ctx: *mut c_void,
}

#[repr(C)]
struct GlFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

const FORMAT_NONE: c_int = 0;
const FORMAT_STRING: c_int = 1;
const FORMAT_FLAG: c_int = 3;
const FORMAT_INT64: c_int = 4;
const FORMAT_DOUBLE: c_int = 5;

const EVENT_NONE: c_int = 0;
const EVENT_SHUTDOWN: c_int = 1;
const EVENT_GET_PROPERTY_REPLY: c_int = 3;
const EVENT_COMMAND_REPLY: c_int = 5;
const EVENT_START_FILE: c_int = 6;
const EVENT_END_FILE: c_int = 7;
const EVENT_PLAYBACK_RESTART: c_int = 21;
const EVENT_PROPERTY_CHANGE: c_int = 22;

const END_FILE_REASON_ERROR: c_int = 4;

const RENDER_PARAM_INVALID: c_int = 0;
const RENDER_PARAM_API_TYPE: c_int = 1;
const RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const RENDER_PARAM_OPENGL_FBO: c_int = 3;
const RENDER_PARAM_FLIP_Y: c_int = 4;
const RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const RENDER_UPDATE_FRAME: u64 = 1;

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Fns {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Fns {
            /// SAFETY: `lib` must be libmpv, whose symbols have these types.
            unsafe fn load(lib: &libloading::Library) -> Result<Fns, String> {
                Ok(Fns {
                    $($name: unsafe {
                        *lib.get(concat!("mpv_", stringify!($name), "\0").as_bytes())
                            .map_err(|e| format!("libmpv lacks mpv_{}: {e}", stringify!($name)))?
                    },)*
                })
            }
        }
    };
}

functions! {
    create: fn() -> Handle;
    initialize: fn(Handle) -> c_int;
    terminate_destroy: fn(Handle);
    set_option_string: fn(Handle, *const c_char, *const c_char) -> c_int;
    command_async: fn(Handle, u64, *mut *const c_char) -> c_int;
    set_property_async: fn(Handle, u64, *const c_char, c_int, *mut c_void) -> c_int;
    get_property_async: fn(Handle, u64, *const c_char, c_int) -> c_int;
    observe_property: fn(Handle, u64, *const c_char, c_int) -> c_int;
    wait_event: fn(Handle, c_double) -> *mut RawEvent;
    set_wakeup_callback: fn(Handle, Option<extern "C" fn(*mut c_void)>, *mut c_void);
    error_string: fn(c_int) -> *const c_char;
    render_context_create: fn(*mut RenderCtx, Handle, *mut RenderParam) -> c_int;
    render_context_set_update_callback: fn(RenderCtx, Option<extern "C" fn(*mut c_void)>, *mut c_void);
    render_context_update: fn(RenderCtx) -> u64;
    render_context_render: fn(RenderCtx, *mut RenderParam) -> c_int;
    render_context_free: fn(RenderCtx);
}

struct Lib {
    fns: Fns,
    _lib: libloading::Library,
}

/// Where libmpv may be: next to the program first (the Windows build ships
/// it there), then wherever the system keeps libraries.
fn candidates() -> Vec<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["libmpv-2.dll", "mpv-2.dll", "mpv-1.dll"]
    } else if cfg!(target_os = "macos") {
        &["libmpv.2.dylib", "libmpv.dylib", "/opt/homebrew/lib/libmpv.dylib", "/usr/local/lib/libmpv.dylib"]
    } else {
        &["libmpv.so.2", "libmpv.so.1", "libmpv.so"]
    };
    let here = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    let mut out = Vec::new();
    if let Some(dir) = &here {
        out.extend(names.iter().filter(|n| !n.contains('/')).map(|n| dir.join(n)));
    }
    out.extend(names.iter().map(PathBuf::from));
    out
}

fn lib() -> Result<&'static Lib, String> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| load(candidates())).as_ref().map_err(Clone::clone)
}

/// The first of `paths` that loads.  Failing that, the first failure: that
/// of the copy next to the program, if there is one, which says more than
/// the names not found elsewhere after it.
fn load(paths: Vec<PathBuf>) -> Result<Lib, String> {
    let mut first = None;
    for path in paths {
        if path.is_absolute() && !path.exists() {
            continue;
        }
        // SAFETY: loading libmpv runs only its own initialisers.
        match unsafe { libloading::Library::new(&path) } {
            Ok(lib) => {
                // SAFETY: this is libmpv; the bound signatures are its own.
                let fns = unsafe { Fns::load(&lib) }?;
                log::info!("using {}", path.display());
                return Ok(Lib { fns, _lib: lib });
            }
            Err(e) => {
                first.get_or_insert_with(|| load_error(&path, &e));
            }
        }
    }
    Err(first.unwrap_or_else(|| "libmpv was not found".into()))
}

/// Why `path` did not load.  On Windows, libloading's own text is only
/// "LoadLibraryExW failed": the reason is the system error under it, which
/// does not name the file.  dlopen's text names the file and the reason.
fn load_error(path: &Path, e: &libloading::Error) -> String {
    match std::error::Error::source(e).and_then(|s| s.downcast_ref::<std::io::Error>()) {
        Some(os) => system_load_error(path, os),
        None => format!("libmpv could not be loaded: {e}"),
    }
}

/// Windows' ERROR_MOD_NOT_FOUND: the DLL, or one that it needs, is missing.
const MOD_NOT_FOUND: i32 = 126;

fn system_load_error(path: &Path, os: &std::io::Error) -> String {
    // Only files that are there are tried by their full path, so what is
    // missing is a DLL that this one needs.
    if path.is_absolute() && os.raw_os_error() == Some(MOD_NOT_FOUND) {
        return format!(
            "libmpv could not be loaded: a DLL that {} needs is missing, such as vulkan-1.dll, which comes with it",
            path.display()
        );
    }
    format!("libmpv could not be loaded: {}: {os}", path.display())
}

/// Whether video playback is available (loads libmpv on first call).
pub fn available() -> Result<(), String> {
    lib().map(|_| ())
}

fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Flag(bool),
    Int(i64),
    Double(f64),
    Str(String),
    None,
}

impl Value {
    fn format(&self) -> c_int {
        match self {
            Value::Flag(_) => FORMAT_FLAG,
            Value::Int(_) => FORMAT_INT64,
            Value::Double(_) => FORMAT_DOUBLE,
            Value::Str(_) => FORMAT_STRING,
            Value::None => FORMAT_NONE,
        }
    }
}

#[derive(Debug)]
pub enum Event {
    /// An asynchronous command finished; `tag` is what it was sent with.
    CommandReply {
        tag: u64,
        error: Option<String>,
    },
    /// mpv started playing the next file.
    StartFile,
    /// Playback of a file ended; `error` says why if it failed.
    EndFile {
        error: Option<String>,
    },
    /// Playback started after loading or seeking: the first frame is shown.
    PlaybackRestart,
    /// An observed property changed, or a `get` finished (`id` is its tag).
    Property {
        id: u64,
        value: Value,
    },
    Shutdown,
}

/// A player.  Dropping it shuts mpv down.
pub struct Mpv {
    lib: &'static Lib,
    h: Handle,
    wake: *mut Wake,
}

extern "C" fn on_wakeup(data: *mut c_void) {
    // SAFETY: `data` is the boxed `Wake` owned by `Mpv`, freed only after
    // mpv is destroyed (no more callbacks).
    let wake = unsafe { &*(data as *const Wake) };
    wake();
}

impl Mpv {
    /// Create a player that draws only through the render API.  `options`
    /// are mpv options set before it starts.
    pub fn new(options: &[(&str, &str)], wake: Wake) -> Result<Mpv, String> {
        let lib = lib()?;
        let f = &lib.fns;
        // SAFETY: plain libmpv calls on a handle we own.
        unsafe {
            let h = (f.create)();
            if h.is_null() {
                return Err("libmpv could not start".into());
            }
            let mut mpv = Mpv { lib, h, wake: Box::into_raw(Box::new(wake)) };
            for (k, v) in options {
                let (k, v) = (cstr(k), cstr(v));
                let r = (f.set_option_string)(h, k.as_ptr(), v.as_ptr());
                if r < 0 {
                    log::debug!("mpv option {k:?}={v:?}: {}", mpv.error(r));
                }
            }
            let r = (f.initialize)(h);
            if r < 0 {
                let e = mpv.error(r);
                (f.terminate_destroy)(h);
                mpv.h = std::ptr::null_mut();
                return Err(format!("libmpv could not start: {e}"));
            }
            (f.set_wakeup_callback)(h, Some(on_wakeup), mpv.wake.cast());
            Ok(mpv)
        }
    }

    fn error(&self, code: c_int) -> String {
        // SAFETY: mpv_error_string returns a static string.
        unsafe { CStr::from_ptr((self.lib.fns.error_string)(code)) }.to_string_lossy().into_owned()
    }

    fn check(&self, r: c_int) -> Result<(), String> {
        if r < 0 { Err(self.error(r)) } else { Ok(()) }
    }

    /// Start a command, e.g. `["loadfile", path]`; its outcome arrives as
    /// `Event::CommandReply` with this `tag`.
    pub fn command(&self, tag: u64, args: &[&str]) -> Result<(), String> {
        let owned: Vec<CString> = args.iter().map(|a| cstr(a)).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        // SAFETY: a NULL-terminated array of C strings; mpv copies them
        // before returning.
        self.check(unsafe { (self.lib.fns.command_async)(self.h, tag, ptrs.as_mut_ptr()) })
    }

    pub fn set_flag(&self, name: &str, v: bool) -> Result<(), String> {
        let mut x: c_int = v.into();
        // SAFETY: FORMAT_FLAG takes a pointer to an int, copied by mpv.
        unsafe { self.set(name, FORMAT_FLAG, (&raw mut x).cast()) }
    }

    pub fn set_double(&self, name: &str, v: f64) -> Result<(), String> {
        let mut x: c_double = v;
        // SAFETY: FORMAT_DOUBLE takes a pointer to a double, copied by mpv.
        unsafe { self.set(name, FORMAT_DOUBLE, (&raw mut x).cast()) }
    }

    /// SAFETY: `data` must point to a value of `format`.
    unsafe fn set(&self, name: &str, format: c_int, data: *mut c_void) -> Result<(), String> {
        let n = cstr(name);
        // SAFETY: per the caller; mpv copies the name and the value.
        self.check(unsafe { (self.lib.fns.set_property_async)(self.h, 0, n.as_ptr(), format, data) })
    }

    /// Read `name` (in the format of `value`); it arrives as
    /// `Event::Property { id, .. }`.
    pub fn get(&self, id: u64, name: &str, value: &Value) -> Result<(), String> {
        let n = cstr(name);
        // SAFETY: plain call; mpv copies the name.
        self.check(unsafe { (self.lib.fns.get_property_async)(self.h, id, n.as_ptr(), value.format()) })
    }

    /// Report changes of `name` as `Event::Property { id, .. }`.
    pub fn observe(&self, id: u64, name: &str, value: &Value) -> Result<(), String> {
        let n = cstr(name);
        // SAFETY: plain call; mpv copies the name.
        self.check(unsafe { (self.lib.fns.observe_property)(self.h, id, n.as_ptr(), value.format()) })
    }

    /// The next pending event, without waiting.
    pub fn next_event(&self) -> Option<Event> {
        loop {
            // SAFETY: the event stays valid until the next wait_event call;
            // everything needed is copied out before that.
            let ev = unsafe { &*(self.lib.fns.wait_event)(self.h, 0.0) };
            match ev.event_id {
                EVENT_NONE => return None,
                EVENT_SHUTDOWN => return Some(Event::Shutdown),
                EVENT_COMMAND_REPLY => {
                    let error = (ev.error < 0).then(|| self.error(ev.error));
                    return Some(Event::CommandReply { tag: ev.reply_userdata, error });
                }
                EVENT_START_FILE => return Some(Event::StartFile),
                EVENT_END_FILE => {
                    // SAFETY: END_FILE carries an mpv_event_end_file.
                    let end = unsafe { &*(ev.data as *const RawEndFile) };
                    let error = (end.reason == END_FILE_REASON_ERROR).then(|| self.error(end.error));
                    return Some(Event::EndFile { error });
                }
                EVENT_PLAYBACK_RESTART => return Some(Event::PlaybackRestart),
                EVENT_PROPERTY_CHANGE | EVENT_GET_PROPERTY_REPLY => {
                    if ev.error < 0 || ev.data.is_null() {
                        return Some(Event::Property { id: ev.reply_userdata, value: Value::None });
                    }
                    // SAFETY: both carry an mpv_event_property whose data
                    // matches its format (or is NULL).
                    let p = unsafe { &*(ev.data as *const RawProperty) };
                    let value = unsafe {
                        match p.format {
                            _ if p.data.is_null() => Value::None,
                            FORMAT_FLAG => Value::Flag(*(p.data as *const c_int) != 0),
                            FORMAT_INT64 => Value::Int(*(p.data as *const i64)),
                            FORMAT_DOUBLE => Value::Double(*(p.data as *const f64)),
                            FORMAT_STRING => Value::Str(CStr::from_ptr(*(p.data as *const *const c_char)).to_string_lossy().into_owned()),
                            _ => Value::None,
                        }
                    };
                    return Some(Event::Property { id: ev.reply_userdata, value });
                }
                _ => continue,
            }
        }
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        // SAFETY: after terminate_destroy no callback can run, so the boxed
        // wake can go.
        unsafe {
            if !self.h.is_null() {
                (self.lib.fns.set_wakeup_callback)(self.h, None, std::ptr::null_mut());
                (self.lib.fns.terminate_destroy)(self.h);
            }
            drop(Box::from_raw(self.wake));
        }
    }
}

pub type GetProc = Box<dyn Fn(&CStr) -> *const c_void>;

/// Draws mpv's video into OpenGL framebuffers.  Must be created, used and
/// dropped on the thread whose GL context is current, and dropped before
/// its `Mpv`.
pub struct Render {
    lib: &'static Lib,
    ctx: RenderCtx,
    get_proc: *mut GetProc,
    wake: *mut Wake,
}

extern "C" fn get_proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    // SAFETY: `ctx` is the boxed GetProc owned by `Render`; `name` is a C
    // string from mpv.
    let f = unsafe { &*(ctx as *const GetProc) };
    f(unsafe { CStr::from_ptr(name) }) as *mut c_void
}

impl Render {
    /// `on_frame` is called (from any thread) when a new frame is ready.
    pub fn new(mpv: &Mpv, get_proc: GetProc, on_frame: Wake) -> Result<Render, String> {
        let lib = mpv.lib;
        let get_proc = Box::into_raw(Box::new(get_proc));
        let wake = Box::into_raw(Box::new(on_frame));
        let api = cstr("opengl");
        let mut init = GlInitParams { get_proc_address, ctx: get_proc.cast() };
        let mut params = [
            RenderParam { kind: RENDER_PARAM_API_TYPE, data: api.as_ptr() as *mut c_void },
            RenderParam { kind: RENDER_PARAM_OPENGL_INIT_PARAMS, data: (&raw mut init).cast() },
            RenderParam { kind: RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
        ];
        let mut ctx: RenderCtx = std::ptr::null_mut();
        // SAFETY: the parameter list is terminated and its data outlives the call.
        let r = unsafe { (lib.fns.render_context_create)(&mut ctx, mpv.h, params.as_mut_ptr()) };
        if r < 0 || ctx.is_null() {
            // SAFETY: not handed to mpv.
            unsafe {
                drop(Box::from_raw(get_proc));
                drop(Box::from_raw(wake));
            }
            return Err(format!("libmpv cannot draw with this OpenGL: {}", mpv.error(r)));
        }
        // SAFETY: `wake` lives until Drop, which clears the callback first.
        unsafe { (lib.fns.render_context_set_update_callback)(ctx, Some(on_wakeup), wake.cast()) };
        Ok(Render { lib, ctx, get_proc, wake })
    }

    /// Whether a new frame should be drawn.  Call after the update callback.
    pub fn update(&self) -> bool {
        // SAFETY: valid context, GL thread.
        unsafe { (self.lib.fns.render_context_update)(self.ctx) & RENDER_UPDATE_FRAME != 0 }
    }

    /// Draw the current frame into framebuffer `fbo` of `w`×`h` pixels,
    /// top row at y = 0 (as textures are sampled).  Returns at once: mpv
    /// hands over each frame when it is due (`video-timing-offset=0`), so
    /// there is nothing to wait for, and waiting would stall the window.
    pub fn render(&self, fbo: u32, w: u32, h: u32) -> Result<(), String> {
        let mut target = GlFbo { fbo: fbo as c_int, w: w as c_int, h: h as c_int, internal_format: 0 };
        // Unflipped, mpv puts the picture's top row at y = 0 of a framebuffer
        // object: texel row 0, which is the top as egui samples textures.
        let mut flip: c_int = 0;
        let mut block: c_int = 0;
        let mut params = [
            RenderParam { kind: RENDER_PARAM_OPENGL_FBO, data: (&raw mut target).cast() },
            RenderParam { kind: RENDER_PARAM_FLIP_Y, data: (&raw mut flip).cast() },
            RenderParam { kind: RENDER_PARAM_BLOCK_FOR_TARGET_TIME, data: (&raw mut block).cast() },
            RenderParam { kind: RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
        ];
        // SAFETY: valid context on the GL thread; params terminated.
        let r = unsafe { (self.lib.fns.render_context_render)(self.ctx, params.as_mut_ptr()) };
        if r < 0 { Err(format!("video render failed ({r})")) } else { Ok(()) }
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        // SAFETY: freeing on the GL thread; callbacks are cleared first, so
        // the boxes are unused afterwards.
        unsafe {
            (self.lib.fns.render_context_set_update_callback)(self.ctx, None, std::ptr::null_mut());
            (self.lib.fns.render_context_free)(self.ctx);
            drop(Box::from_raw(self.get_proc));
            drop(Box::from_raw(self.wake));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy next to the program that will not load is what the message
    /// is about, not the names tried after it.
    #[cfg(unix)]
    #[test]
    fn the_first_failure_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("libmpv.so.2");
        std::fs::write(&bundled, b"not a library").unwrap();
        let missing = dir.path().join("gone.so");
        let names = vec![missing, bundled.clone(), PathBuf::from("libinstant-slideshow-none.so")];
        let why = load(names).err().unwrap();
        assert!(why.contains(&bundled.display().to_string()), "{why}");
        assert!(!why.contains("instant-slideshow-none"), "{why}");
    }

    #[test]
    fn a_missing_dependency_is_said() {
        let bundled = std::env::temp_dir().join("libmpv-2.dll");
        let why = system_load_error(&bundled, &std::io::Error::from_raw_os_error(MOD_NOT_FOUND));
        assert!(why.contains(&format!("a DLL that {} needs is missing", bundled.display())), "{why}");
        // A name looked up on the search path may itself be what is missing.
        let why = system_load_error(Path::new("mpv-2.dll"), &std::io::Error::from_raw_os_error(MOD_NOT_FOUND));
        assert!(why.starts_with("libmpv could not be loaded: mpv-2.dll: "), "{why}");
        // Other reasons are the system's own words.
        let denied = std::io::Error::from_raw_os_error(5);
        assert_eq!(system_load_error(&bundled, &denied), format!("libmpv could not be loaded: {}: {denied}", bundled.display()));
    }
}
