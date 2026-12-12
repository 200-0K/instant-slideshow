//! Keeping the display on while a slideshow plays.  Nobody touches the
//! mouse or keyboard during one, so the system would otherwise turn the
//! screen off, then sleep.
//!
//! - Windows: the window's thread asks for the display (and the system) to
//!   stay on, until it says otherwise.
//! - Linux: the desktop's screen saver is inhibited over D-Bus
//!   (`org.freedesktop.ScreenSaver`, which GNOME, KDE, Xfce and others
//!   offer), from a thread of its own; the inhibition ends with the
//!   connection, so also when the app does.

#[derive(Default)]
pub struct Awake {
    on: bool,
    #[cfg(target_os = "linux")]
    screensaver: Option<std::sync::mpsc::Sender<bool>>,
}

impl Awake {
    /// Keep the display on, or let it sleep again.  Call from the window's
    /// thread.
    pub fn set(&mut self, on: bool) {
        if on == self.on {
            return;
        }
        self.on = on;
        log::debug!("keep the display on: {on}");
        #[cfg(windows)]
        {
            use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
            let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
            // SAFETY: a plain call; the request belongs to this thread,
            // which lives as long as the window.
            unsafe { SetThreadExecutionState(flags) };
        }
        #[cfg(target_os = "linux")]
        {
            let tx = self.screensaver.get_or_insert_with(screensaver);
            let _ = tx.send(on);
        }
    }
}

/// A thread that inhibits the screen saver while told to.
#[cfg(target_os = "linux")]
fn screensaver() -> std::sync::mpsc::Sender<bool> {
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let run = move || {
        let bus = match zbus::blocking::Connection::session() {
            Ok(bus) => bus,
            Err(e) => return log::info!("cannot keep the display on: {e}"),
        };
        let mut cookie: Option<u32> = None;
        for on in rx {
            if on && cookie.is_none() {
                let reply = call(&bus, "Inhibit", &("Instant Slideshow", "Playing a slideshow"));
                cookie = reply.and_then(|r| r.body().deserialize().ok());
            } else if let (false, Some(c)) = (on, cookie.take()) {
                call(&bus, "UnInhibit", &(c,));
            }
        }
    };
    if let Err(e) = std::thread::Builder::new().name("screensaver".into()).spawn(run) {
        log::warn!("cannot keep the display on: {e}");
    }
    tx
}

#[cfg(target_os = "linux")]
fn call<B>(bus: &zbus::blocking::Connection, method: &str, body: &B) -> Option<zbus::message::Message>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    const SERVICE: &str = "org.freedesktop.ScreenSaver";
    bus.call_method(Some(SERVICE), "/org/freedesktop/ScreenSaver", Some(SERVICE), method, body)
        .inspect_err(|e| log::info!("screen saver {method}: {e}"))
        .ok()
}
