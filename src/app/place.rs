//! Where the window opens, and keeping track of where it is.
//!
//! What is saved is the window's last *normal* rectangle (not minimised,
//! maximised or fullscreen), with flags for maximised and fullscreen, as
//! Windows itself remembers windows.  A minimised window on Windows sits at
//! (-32000, -32000) with no size, which must never be saved.

use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::window::Window;

use crate::store::WindowPlace;

/// A monitor's rectangle and scale factor.
pub type Monitor = (PhysicalPosition<i32>, PhysicalSize<u32>, f64);

/// The window is never smaller than this.
pub const MIN_SIZE: PhysicalSize<u32> = PhysicalSize::new(360, 240);

/// A window with no saved place opens this big (in points), but no bigger
/// than this share of its monitor, so it clears the taskbar.
const FIRST_SIZE: (f64, f64) = (1280.0, 800.0);
const MAX_SHARE: f64 = 0.85;

/// How much of the top bar must lie on a monitor for a saved place to be
/// used: enough to see it and grab it.
const GRAB: (i64, i64) = (100, 20);
const BAR: i64 = 40;

/// Where the window opens: where it was, if a monitor still shows enough of
/// it, or else centred on the main monitor, maximised or fullscreen as it
/// was.  None when no monitor is known: the system then places it.
pub fn opening(saved: Option<WindowPlace>, monitors: &[Monitor], main: Option<Monitor>) -> Option<WindowPlace> {
    match saved {
        Some(p) if monitors.is_empty() || reachable(&p, monitors) => Some(p),
        _ => {
            let first = centred(main.or_else(|| monitors.first().copied())?);
            Some(saved.map_or(first, |p| WindowPlace { fullscreen: p.fullscreen, maximized: p.maximized, ..first }))
        }
    }
}

/// Whether enough of the place's top bar lies on one monitor to grab it.
/// Monitors come and go (a laptop leaves its dock), and older versions saved
/// the place of a window closed while minimised.
fn reachable(p: &WindowPlace, monitors: &[Monitor]) -> bool {
    let overlap = |a: i64, a_len: i64, b: i64, b_len: i64| ((a + a_len).min(b + b_len) - a.max(b)).max(0);
    let (x, y, width) = (i64::from(p.x), i64::from(p.y), i64::from(p.width));
    monitors.iter().any(|(at, size, _)| {
        let (mx, my) = (i64::from(at.x), i64::from(at.y));
        overlap(x, width, mx, i64::from(size.width)) >= GRAB.0.min(width) && overlap(y, BAR, my, i64::from(size.height)) >= GRAB.1
    })
}

/// The first size, scaled for the monitor and fitted to it, in its middle.
fn centred((at, size, scale): Monitor) -> WindowPlace {
    let fit = |want: f64, room: u32| (want * scale).min(f64::from(room) * MAX_SHARE).round() as u32;
    let (width, height) = (fit(FIRST_SIZE.0, size.width), fit(FIRST_SIZE.1, size.height));
    WindowPlace {
        x: at.x + (size.width - width) as i32 / 2,
        y: at.y + (size.height - height) as i32 / 2,
        width,
        height,
        fullscreen: false,
        maximized: false,
    }
}

/// The size the window opens at in `p`.
pub fn size(p: &WindowPlace) -> PhysicalSize<u32> {
    PhysicalSize::new(p.width.max(MIN_SIZE.width), p.height.max(MIN_SIZE.height))
}

/// Put a new window back at its saved size and place, before it goes
/// fullscreen or maximised, so leaving those returns there.  Windows makes
/// it on the main monitor and only then moves it to the saved place,
/// keeping its size in points: on a monitor of another scale it would open
/// larger or smaller at every start.
#[cfg(windows)]
pub fn reapply(window: &Window, p: &WindowPlace) {
    if window.inner_size() != size(p) {
        let _ = window.request_inner_size(size(p));
        window.set_outer_position(PhysicalPosition::new(p.x, p.y));
    }
}

/// `place` brought up to date with the window, unless it is minimised: its
/// rectangle while normal, and whether it is maximised or fullscreen.
pub fn observe(place: Option<WindowPlace>, window: &Window) -> Option<WindowPlace> {
    if window.is_minimized() == Some(true) {
        return place;
    }
    let (fullscreen, maximized) = (window.fullscreen().is_some(), window.is_maximized());
    let size = window.inner_size();
    let normal = !fullscreen && !maximized && size.width > 0 && size.height > 0;
    let mut p = match place {
        Some(p) if !normal => p,
        _ => {
            // Positions are unknown on Wayland: keep what there was.
            let at = window.outer_position().ok().or(place.map(|p| PhysicalPosition::new(p.x, p.y))).unwrap_or_default();
            WindowPlace { x: at.x, y: at.y, width: size.width, height: size.height, fullscreen, maximized }
        }
    };
    p.fullscreen = fullscreen;
    p.maximized = maximized;
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(x: i32, y: i32, width: u32, height: u32, scale: f64) -> Monitor {
        (PhysicalPosition::new(x, y), PhysicalSize::new(width, height), scale)
    }

    fn place(x: i32, y: i32, width: u32, height: u32) -> WindowPlace {
        WindowPlace { x, y, width, height, fullscreen: false, maximized: false }
    }

    const LAPTOP: Monitor = (PhysicalPosition::new(0, 0), PhysicalSize::new(1366, 768), 1.0);

    #[test]
    fn a_visible_place_is_kept() {
        let monitors = [LAPTOP, monitor(1366, 0, 1920, 1080, 1.0)];
        let saved = place(1500, 100, 800, 600);
        assert_eq!(opening(Some(saved), &monitors, Some(LAPTOP)), Some(saved));
        // Mostly off the left edge, but the bar can still be grabbed.
        let edge = place(-650, 50, 800, 600);
        assert_eq!(opening(Some(edge), &monitors, Some(LAPTOP)), Some(edge));
    }

    #[test]
    fn an_unreachable_place_opens_centred_as_it_was() {
        // Saved while minimised on Windows.
        let minimised = place(-32000, -32000, 0, 0);
        assert_eq!(opening(Some(minimised), &[LAPTOP], Some(LAPTOP)), Some(place(102, 57, 1161, 653)));
        // On a monitor that is no longer there, fullscreen.
        let gone = WindowPlace { fullscreen: true, ..place(2000, 100, 800, 600) };
        let opened = opening(Some(gone), &[LAPTOP], Some(LAPTOP)).unwrap();
        assert!(opened.fullscreen && opened.x < 1366);
        // The top bar above the screen cannot be grabbed.
        assert_ne!(opening(Some(place(100, -30, 800, 600)), &[LAPTOP], None), Some(place(100, -30, 800, 600)));
    }

    #[test]
    fn the_first_place_is_scaled_and_fits_the_monitor() {
        let big = monitor(1920, 0, 3840, 2160, 2.0);
        assert_eq!(opening(None, &[LAPTOP, big], Some(big)), Some(place(2560, 280, 2560, 1600)));
        assert_eq!(opening(None, &[LAPTOP], None), Some(place(102, 57, 1161, 653)));
        assert_eq!(opening(None, &[], None), None);
    }
}
