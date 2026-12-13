//! Scripted runs for benchmarks (the hidden `--bench MODE` option).
//!
//! Injects the same input, at the same moments, as the harness that drives
//! the original app (see BENCHMARKS.md), and reports what it measured as one
//! JSON line on stdout.  Times are counted from the launch stamp in the
//! environment variable `T0` (nanoseconds since the Unix epoch, taken by
//! the shell just before starting the app) when it is set, so process start
//! is included as a user sees it.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::viewer::Action;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Quit as soon as the first picture is on screen.
    Startup,
    /// Seven times: wait until the slide is shown, 300 ms more, then Next.
    Nav,
    /// Twenty Nexts 50 ms apart, then wait for the twentieth slide.
    Rapid,
    /// Sit on one slide for 10 s, measuring CPU use and redraws.
    Idle,
    /// Play an animation for 10 s, measuring CPU use and frame pacing.
    Anim,
    /// Next every 250 ms for 60 s, sampling memory once a second.
    Soak,
}

impl Mode {
    pub fn parse(s: &str) -> Result<Mode, String> {
        Ok(match s {
            "startup" => Mode::Startup,
            "nav" => Mode::Nav,
            "rapid" => Mode::Rapid,
            "idle" => Mode::Idle,
            "anim" => Mode::Anim,
            "soak" => Mode::Soak,
            _ => return Err(format!("unknown benchmark {s:?} (startup, nav, rapid, idle, anim, soak)")),
        })
    }
}

const NAV_STEPS: usize = 7;
const RAPID_KEYS: usize = 20;
const MEASURE: Duration = Duration::from_secs(10);
const GIVE_UP: Duration = Duration::from_secs(90);

pub(crate) struct Bench {
    mode: Mode,
    launch: Instant,
    /// Slides as they appeared: when, and their position.
    shown: Vec<(Instant, Option<usize>)>,
    last_shown: Option<u32>,
    /// When each injected Next was sent.
    keys: Vec<Instant>,
    frames: Vec<Instant>,
    /// Start of the measuring window: time, CPU seconds, frames so far.
    window: Option<(Instant, f64, usize)>,
    longest_turn: Duration,
    turn_began: Instant,
    rss: Vec<f64>,
    next_sample: Option<Instant>,
    /// Soak length: 60 s, or `BENCH_SOAK_S`.
    soak: Duration,
}

impl Bench {
    pub fn new(mode: Mode, started: Instant) -> Bench {
        let launch = std::env::var("T0")
            .ok()
            .and_then(|t| t.parse::<u64>().ok())
            .and_then(|t0| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
                Instant::now().checked_sub(now.checked_sub(Duration::from_nanos(t0))?)
            })
            .unwrap_or(started);
        Bench {
            mode,
            launch,
            shown: Vec::new(),
            last_shown: None,
            keys: Vec::new(),
            frames: Vec::new(),
            window: None,
            longest_turn: Duration::ZERO,
            turn_began: started,
            rss: Vec::new(),
            next_sample: None,
            soak: Duration::from_secs(std::env::var("BENCH_SOAK_S").ok().and_then(|s| s.parse().ok()).unwrap_or(60)),
        }
    }

    /// After each frame: `current` is the slide and `picture` whether it was
    /// on screen in that frame.
    pub fn on_frame(&mut self, now: Instant, current: Option<u32>, position: Option<usize>, picture: bool) {
        self.frames.push(now);
        if picture && current.is_some() && current != self.last_shown {
            self.last_shown = current;
            self.shown.push((now, position));
        }
    }

    /// The event loop woke up.
    pub fn begin_turn(&mut self, now: Instant) {
        self.turn_began = now;
    }

    /// The event loop is about to sleep: how long this turn kept the main
    /// thread busy.
    pub fn end_turn(&mut self, now: Instant) {
        if !self.keys.is_empty() || self.mode != Mode::Rapid {
            self.longest_turn = self.longest_turn.max(now - self.turn_began);
        }
    }

    /// Next, if `gap` has passed since the last one.
    fn press_every(&mut self, now: Instant, gap: Duration) -> Option<Action> {
        self.keys.last().is_none_or(|&k| now.duration_since(k) >= gap).then(|| {
            self.keys.push(now);
            Action::Next
        })
    }

    /// Input to inject now, and whether the run is over.
    pub fn tick(&mut self, now: Instant) -> (Option<Action>, bool) {
        if now.duration_since(self.launch) > GIVE_UP + self.soak {
            return (None, true);
        }
        let (Some(&(first, _)), Some(&(last, _))) = (self.shown.first(), self.shown.last()) else { return (None, false) };
        match self.mode {
            Mode::Startup => (None, true),
            Mode::Nav => {
                if self.shown.len() > NAV_STEPS {
                    (None, true)
                } else if self.shown.len() == self.keys.len() + 1 && now.duration_since(last) >= Duration::from_millis(300) {
                    self.keys.push(now);
                    (Some(Action::Next), false)
                } else {
                    (None, false)
                }
            }
            Mode::Rapid => {
                if self.keys.len() < RAPID_KEYS {
                    return (self.press_every(now, Duration::from_millis(50)), false);
                }
                (None, self.shown.last().is_some_and(|s| s.1 == Some(RAPID_KEYS)))
            }
            Mode::Idle | Mode::Anim => {
                // Measured once the controls shown at launch have faded.
                if self.window.is_none() && now.duration_since(first) >= Duration::from_secs(3) {
                    self.window = Some((now, cpu_seconds(), self.frames.len()));
                }
                (None, self.window.is_some_and(|w| now.duration_since(w.0) >= MEASURE))
            }
            Mode::Soak => {
                if self.next_sample.is_none_or(|t| now >= t) {
                    self.rss.push(rss_mb().0);
                    self.next_sample = Some(now + Duration::from_secs(1));
                }
                if now.duration_since(first) >= self.soak {
                    return (None, true);
                }
                (self.press_every(now, Duration::from_millis(250)), false)
            }
        }
    }

    /// When `tick` next needs to run.
    pub fn deadline(&self, now: Instant) -> Instant {
        let step = match self.mode {
            Mode::Rapid => 10,
            Mode::Nav | Mode::Soak => 20,
            _ => 500,
        };
        now + Duration::from_millis(step)
    }

    /// The results, as one line of JSON.
    pub fn report(&self, now: Instant) -> String {
        let ms = |d: Duration| one_decimal(d.as_secs_f64() * 1e3);
        let mut out = serde_json::Map::new();
        let mut put = |k: &str, v: serde_json::Value| {
            out.insert(k.into(), v);
        };
        put("mode", format!("{:?}", self.mode).to_lowercase().into());
        if let Some(&(first, _)) = self.shown.first() {
            put("first_image_ms", ms(first.duration_since(self.launch)).into());
        }
        match self.mode {
            Mode::Nav => {
                let lat: Vec<f64> = self.keys.iter().zip(self.shown.iter().skip(1)).map(|(k, s)| ms(s.0.duration_since(*k))).collect();
                put("nav_latency_ms", lat.into());
            }
            Mode::Rapid => {
                if let (Some(k), Some(s)) = (self.keys.last(), self.shown.last()) {
                    put("settle_after_last_key_ms", ms(s.0.saturating_duration_since(*k)).into());
                }
                put("images_shown_during_burst", (self.shown.len().saturating_sub(1)).into());
                put("longest_main_thread_turn_ms", ms(self.longest_turn).into());
            }
            Mode::Idle | Mode::Anim => {
                if let Some((t, cpu, f)) = self.window {
                    let span = now.duration_since(t).as_secs_f64();
                    put("cpu_pct", one_decimal((cpu_seconds() - cpu) / span * 100.0).into());
                    let frames = &self.frames[f..];
                    put("frames_per_s", one_decimal(frames.len() as f64 / span).into());
                    let mut gaps: Vec<Duration> = frames.windows(2).map(|w| w[1] - w[0]).collect();
                    gaps.sort();
                    if let Some(&max) = gaps.last() {
                        put("frame_gap_ms_p50", ms(gaps[gaps.len() / 2]).into());
                        put("frame_gap_ms_p99", ms(gaps[gaps.len() * 99 / 100]).into());
                        put("frame_gap_ms_max", ms(max).into());
                    }
                }
            }
            Mode::Soak => {
                put("slides_shown", self.shown.len().into());
                if let (Some(first), Some(last)) = (self.rss.first(), self.rss.last()) {
                    put("rss_mb_start", first.round().into());
                    put("rss_mb_max", self.rss.iter().cloned().fold(0.0, f64::max).round().into());
                    put("rss_mb_end", last.round().into());
                    let every_10s: Vec<f64> = self.rss.iter().step_by(10).map(|r| r.round()).collect();
                    put("rss_mb_every_10s", every_10s.into());
                }
            }
            Mode::Startup => {}
        }
        let (rss, peak) = rss_mb();
        put("rss_mb", rss.round().into());
        put("peak_rss_mb", peak.round().into());
        serde_json::Value::Object(out).to_string()
    }
}

fn one_decimal(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Resident memory now and at its peak, in MB (the working set on Windows).
#[cfg(not(windows))]
pub fn rss_mb() -> (f64, f64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
            .map_or(0.0, |kb| kb / 1024.0)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

#[cfg(windows)]
pub fn rss_mb() -> (f64, f64) {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: `c` is a counters struct of the size it says.
    if !unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) }.as_bool() {
        return (0.0, 0.0);
    }
    let mb = |b: usize| b as f64 / (1024.0 * 1024.0);
    (mb(c.WorkingSetSize), mb(c.PeakWorkingSetSize))
}

/// CPU time used by the process so far, in seconds.
#[cfg(not(windows))]
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // Fields after the parenthesised command name; utime and stime are the
    // 14th and 15th fields overall, in clock ticks (100 per second).
    let rest = stat.rsplit_once(')').map_or("", |r| r.1);
    let f: Vec<&str> = rest.split_whitespace().collect();
    let tick = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    (tick(11) + tick(12)) / 100.0
}

#[cfg(windows)]
fn cpu_seconds() -> f64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: four FILETIMEs to fill in.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) }.is_err() {
        return 0.0;
    }
    // In units of 100 ns.
    let secs = |t: FILETIME| ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 1e7;
    secs(kernel) + secs(user)
}
