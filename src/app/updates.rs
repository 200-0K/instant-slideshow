//! Updates as the start screen shows them.  Once a day it asks for the
//! newest version, unless the settings say not to, and offers it.  Nothing
//! is downloaded before the user asks for it, and nothing here touches a
//! slideshow.  The work itself (see `update`) runs on threads of its own.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::media::loader::Wake;
use crate::store::{self, Settings};
use crate::update::{self, Cancel, Failure, Release, Server, Step, Version};

const DAY: i64 = 24 * 60 * 60;
/// After no answer, or before a new release has all its files.
const SOON: i64 = 60 * 60;

/// What the start screen says about updates.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    #[default]
    Nothing,
    /// Asking for the newest version, because the user wants to know.
    Asking,
    /// This is the newest.
    Newest,
    /// A newer one is out; updating to it may have failed before.
    Out {
        version: Version,
        failed: bool,
    },
    /// So many percent are here.
    Downloading(Version, u64),
    Installing(Version),
    /// In place, for the next start.
    Ready(Version),
    /// This is the first start of a new version.
    Updated,
}

/// What the start screen's buttons ask for.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    /// Is there a newer version?
    Look,
    /// Update to the one that is out.
    Install,
    Cancel,
    /// Start the new version.
    Restart,
    /// Show a version's page in the browser.
    Page(Version),
}

enum Event {
    /// The answer to a question by the user, or by the clock.
    Answered {
        by_user: bool,
        newest: Result<Option<Release>, String>,
    },
    Step(Version, Step, u64),
    Installed(Version),
    Failed(Failure),
    /// The last update has been tidied up; it was from this version.
    Tidied(Version),
    /// The page could not be shown.
    NoBrowser(String),
}

/// What an event means for the app, besides the new status.
#[derive(Default)]
pub struct News {
    /// To be saved.
    pub heard: Option<store::Updates>,
    pub error: Option<String>,
    /// The new version is in place.
    pub installed: bool,
}

pub struct Updates {
    /// The program's file, as it was at the start: see `update::program`.
    exe: Option<PathBuf>,
    pub status: Status,
    /// A question is on its way.
    asking: bool,
    /// Ends the update at work.
    cancel: Option<Arc<Cancel>>,
    events: (Sender<Event>, Receiver<Event>),
    wake: Wake,
}

impl Updates {
    /// `heard` is what the last run heard.
    pub fn new(heard: &store::Updates, wake: Wake) -> Updates {
        let newest = heard.newest.as_deref().and_then(Version::parse).filter(|v| *v > Version::current());
        let status = newest.map_or(Status::Nothing, |version| Status::Out { version, failed: false });
        Updates { exe: update::program(), status, asking: false, cancel: None, events: channel(), wake }
    }

    /// Remove what the last update left behind.
    pub fn tidy_up(&self) {
        let Some(exe) = self.exe.clone() else { return };
        self.spawn(move |send| {
            if let Some(before) = update::clean_up(&exe) {
                send(Event::Tidied(before));
            }
        });
    }

    /// Ask for the newest version if it is time to.  Called while the start
    /// screen is up.
    pub fn look_if_due(&mut self, settings: &Settings, heard: &store::Updates) {
        let busy = self.asking || self.cancel.is_some() || matches!(self.status, Status::Ready(_));
        if settings.check_for_updates && due(heard.ask_after, store::now()) && !busy {
            self.look(false);
        }
    }

    fn look(&mut self, by_user: bool) {
        if by_user && self.out().is_none() {
            self.status = Status::Asking;
        }
        self.asking = true;
        self.spawn(move |send| send(Event::Answered { by_user, newest: Server::github().newest() }));
    }

    pub fn ask(&mut self, ask: Ask) {
        match ask {
            Ask::Look => self.look(true),
            Ask::Install => self.install(),
            Ask::Cancel => self.stop(),
            // The app's part.
            Ask::Restart => {}
            Ask::Page(version) => self.show_page(version.page()),
        }
    }

    fn install(&mut self) {
        let Status::Out { version, .. } = self.status else { return };
        if !update::packaged() {
            return self.show_page(version.page());
        }
        let Some(exe) = self.exe.clone() else { return };
        let cancel = Arc::new(Cancel::default());
        self.cancel = Some(cancel.clone());
        self.status = Status::Downloading(version, 0);
        self.spawn(move |send| {
            let server = Server::github();
            let done = server.newest().map_err(Failure::Other).and_then(|newest| {
                // It may be newer than the one offered.
                let release = newest.ok_or("the new version's files are still being made, try again in half an hour")?;
                if release.version <= Version::current() {
                    return Err("it is no longer on offer".into());
                }
                let size = release.package.as_ref().map_or(0, |p| p.size).max(1);
                let last = std::cell::Cell::new(None);
                update::install(&server, &release, &exe, &cancel, &|step| {
                    let percent = if let Step::Downloaded(n) = step { n * 100 / size } else { 100 };
                    // Not a frame for every piece of the download.
                    if last.replace(Some(percent)) != Some(percent) || step == Step::Installing {
                        send(Event::Step(release.version, step, percent));
                    }
                })?;
                Ok(release.version)
            });
            send(done.map_or_else(Event::Failed, Event::Installed));
        });
    }

    /// End an update that is at work, unless it is done.  Afterwards the
    /// program may exit.
    pub fn stop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    fn show_page(&self, page: String) {
        self.spawn(move |send| {
            if let Err(e) = opener::open_browser(&page) {
                log::warn!("cannot show {page}: {e}");
                send(Event::NoBrowser(page));
            }
        });
    }

    /// The next thing the threads have to say, if there is any.
    pub fn news(&mut self) -> Option<News> {
        let event = self.events.1.try_recv().ok()?;
        let mut news = News::default();
        let current = Version::current();
        match event {
            Event::Answered { by_user, newest } => {
                self.asking = false;
                let told = matches!(newest, Ok(Some(_)));
                let (newest, wait) = match newest {
                    Ok(release) => (release.map(|r| r.version), if told { DAY } else { SOON }),
                    Err(why) => {
                        log::info!("no answer about the newest version: {why}");
                        if by_user {
                            news.error = Some(format!("Cannot check for updates: {why}."));
                        }
                        (None, SOON)
                    }
                };
                // An update may have begun meanwhile.
                if !matches!(self.status, Status::Downloading(..) | Status::Installing(_) | Status::Ready(_)) {
                    let offered = self.out().is_some();
                    match newest.filter(|v| *v > current) {
                        Some(version) => self.status = Status::Out { version, failed: false },
                        None if by_user && news.error.is_none() && (told || !offered) => self.status = Status::Newest,
                        // Or the one offered was taken back.
                        None if self.status == Status::Asking || (told && offered) => self.status = Status::Nothing,
                        None => {}
                    }
                }
                let known = if told { None } else { self.out() };
                let newest = newest.or(known).filter(|v| *v > current).map(|v| v.to_string());
                news.heard = Some(store::Updates { newest, ask_after: store::now() + wait });
            }
            Event::Step(version, step, percent) => {
                self.status = match step {
                    Step::Downloaded(_) => Status::Downloading(version, percent),
                    Step::Installing => Status::Installing(version),
                }
            }
            Event::Installed(version) => {
                self.cancel = None;
                self.status = Status::Ready(version);
                news.installed = true;
            }
            Event::Failed(failure) => {
                self.cancel = None;
                if let Some(version) = self.out() {
                    self.status = Status::Out { version, failed: failure != Failure::Cancelled };
                    news.error = match failure {
                        Failure::Cancelled => None,
                        Failure::Folder => {
                            self.show_page(version.page());
                            Some("The app cannot change the folder it is in. The new version's page opens in your browser: download it there.".into())
                        }
                        Failure::Other(why) => Some(format!("The update did not work, so this is still version {current}: {why}.")),
                    };
                }
            }
            Event::Tidied(before) => {
                log::info!("updated from {before} to {current}");
                if self.status == Status::Nothing && before < current {
                    self.status = Status::Updated;
                }
            }
            Event::NoBrowser(page) => news.error = Some(format!("Cannot open the browser. The page is {page}")),
        }
        Some(news)
    }

    /// The newer version that is out, whatever is being done about it.
    fn out(&self) -> Option<Version> {
        match self.status {
            Status::Out { version, .. } | Status::Downloading(version, _) | Status::Installing(version) | Status::Ready(version) => {
                Some(version)
            }
            Status::Nothing | Status::Asking | Status::Newest | Status::Updated => None,
        }
    }

    /// Start the new version in the place of this one, which has ended.
    pub fn restart(&self) -> std::io::Result<()> {
        self.exe.as_deref().map_or(Ok(()), update::restart)
    }

    /// Run `work` on a thread; what it sends wakes the app.
    fn spawn(&self, work: impl FnOnce(&dyn Fn(Event)) + Send + 'static) {
        let (tx, wake) = (self.events.0.clone(), self.wake.clone());
        let run = move || {
            work(&|event| {
                let _ = tx.send(event);
                wake();
            });
        };
        if let Err(e) = std::thread::Builder::new().name("update".into()).spawn(run) {
            log::warn!("no thread for updates: {e}");
        }
    }
}

/// Whether it is time to ask again.  A clock that was a year ahead must not
/// put it off for a year.
fn due(ask_after: i64, now: i64) -> bool {
    !(now..=now + DAY).contains(&ask_after) || ask_after == now
}

#[cfg(test)]
mod tests {
    use super::*;

    fn updates(newest: Option<&str>) -> Updates {
        Updates::new(&store::Updates { newest: newest.map(String::from), ask_after: 0 }, Arc::new(|| {}))
    }

    fn after(u: &mut Updates, event: Event) -> News {
        u.events.0.send(event).unwrap();
        u.news().unwrap()
    }

    fn version(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn answer(by_user: bool, newest: &str) -> Event {
        Event::Answered { by_user, newest: Ok(Some(Release { version: version(newest), package: None })) }
    }

    #[test]
    fn a_newer_version_is_offered_until_it_is_there() {
        // As last heard, without asking again.
        let out = Status::Out { version: version("999.0.0"), failed: false };
        assert_eq!(updates(Some("999.0.0")).status, out);
        // This one, or one before it.
        for old in ["1.0.0", env!("CARGO_PKG_VERSION"), "nonsense"] {
            assert_eq!(updates(Some(old)).status, Status::Nothing, "{old}");
        }

        let mut u = updates(None);
        let news = after(&mut u, answer(false, "999.0.0"));
        assert_eq!(u.status, out);
        assert_eq!(news.heard.unwrap().newest.as_deref(), Some("999.0.0"));
        // No answer later on does not take it back.
        let news = after(&mut u, Event::Answered { by_user: false, newest: Err("offline".into()) });
        assert_eq!((&u.status, news.error), (&out, None));
        assert_eq!(news.heard.unwrap().newest.as_deref(), Some("999.0.0"));
        // Its release was taken back.
        let news = after(&mut u, answer(false, env!("CARGO_PKG_VERSION")));
        assert_eq!((&u.status, news.heard.unwrap().newest), (&Status::Nothing, None));
    }

    #[test]
    fn only_the_user_hears_that_there_is_nothing_new() {
        let current = env!("CARGO_PKG_VERSION");
        let mut u = updates(None);
        let news = after(&mut u, answer(false, current));
        assert_eq!((&u.status, news.error), (&Status::Nothing, None));
        let heard = news.heard.unwrap();
        assert!(heard.newest.is_none() && heard.ask_after > store::now() + DAY - 60);
        after(&mut u, answer(true, current));
        assert_eq!(u.status, Status::Newest);
        u.status = Status::Asking;
        let news = after(&mut u, Event::Answered { by_user: true, newest: Err("offline".into()) });
        assert!(u.status == Status::Nothing && news.error.unwrap().contains("offline"));
    }

    #[test]
    fn an_update_that_fails_can_be_tried_again() {
        let mut u = updates(Some("999.0.0"));
        u.cancel = Some(Arc::default());
        after(&mut u, Event::Step(version("999.0.0"), Step::Downloaded(5), 5));
        assert_eq!(u.status, Status::Downloading(version("999.0.0"), 5));
        // An answer meanwhile changes nothing.
        after(&mut u, answer(false, "999.0.0"));
        assert_eq!(u.status, Status::Downloading(version("999.0.0"), 5));
        let news = after(&mut u, Event::Failed(Failure::Other("the cat sat on it".into())));
        assert!(news.error.unwrap().contains("the cat sat on it") && !news.installed);
        assert_eq!(u.status, Status::Out { version: version("999.0.0"), failed: true });
        let news = after(&mut u, Event::Failed(Failure::Cancelled));
        assert_eq!((&u.status, news.error), (&Status::Out { version: version("999.0.0"), failed: false }, None));
        assert!(after(&mut u, Event::Installed(version("999.0.0"))).installed);
        assert_eq!(u.status, Status::Ready(version("999.0.0")));
    }

    #[test]
    fn it_asks_once_a_day() {
        let now = 1_000_000_000;
        assert!(due(0, now) && due(now, now) && due(now + DAY + 1, now));
        assert!(!due(now + 1, now) && !due(now + DAY, now));
    }
}
