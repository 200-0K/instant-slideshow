//! Asking drives that may not answer: one that is asleep, or out of reach,
//! would otherwise hold up whoever asks, for as long as the system waits.

use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long the drives of several folders have to answer, before what was
/// asked for goes on without.
pub const ANSWER: Duration = Duration::from_millis(500);

/// How many are asked at once: enough that some that do not answer leave
/// room for the others, however many files are asked about.
const AT_ONCE: usize = 32;

/// The answers to several questions, as they come: which one it is, and
/// what it says.  They end with the last.
pub struct Answers<T>(mpsc::Receiver<(usize, T)>);

/// Ask all of `asks` at once, on threads of their own (AT_ONCE of them).
/// Once the answers are not wanted any more, no further one is asked.
pub fn ask<T, F>(asks: impl IntoIterator<Item = F>) -> Answers<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let asks: Vec<_> = asks.into_iter().enumerate().collect();
    let threads = asks.len().min(AT_ONCE);
    let asks = Arc::new(Mutex::new(asks.into_iter()));
    let (tx, rx) = mpsc::channel();
    for _ in 0..threads {
        let (asks, tx) = (asks.clone(), tx.clone());
        let run = move || {
            loop {
                // On a line of its own: the lock is not held while asking.
                let next = asks.lock().expect("the list of questions").next();
                let Some((i, ask)) = next else { return };
                if tx.send((i, ask())).is_err() {
                    return;
                }
            }
        };
        let _ = std::thread::Builder::new().name("check".into()).spawn(run);
    }
    Answers(rx)
}

impl<T> Answers<T> {
    /// Those that come by `deadline`.
    pub fn by(&self, deadline: Instant) -> impl Iterator<Item = (usize, T)> + '_ {
        std::iter::from_fn(move || self.0.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok())
    }

    /// All the others, however long they take.
    pub fn rest(&self) -> impl Iterator<Item = (usize, T)> + '_ {
        self.0.iter()
    }
}

/// `one`'s answer, if it comes by `deadline`.
pub fn within<T: Send + 'static>(deadline: Instant, one: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    ask([one]).by(deadline).next().map(|(_, answer)| answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_that_does_not_answer_holds_up_no_other() {
        let start = Instant::now();
        let asks = [0u64, 5, 60_000].map(|ms| move || std::thread::sleep(Duration::from_millis(ms)));
        let came: Vec<usize> = ask(asks).by(start + Duration::from_millis(300)).map(|(i, ())| i).collect();
        assert_eq!(came, [0, 1]);
        // All that answer have: nothing to wait for.
        assert_eq!(ask([|| 7]).by(start + Duration::from_secs(60)).collect::<Vec<_>>(), [(0, 7)]);
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn late_answers_can_be_waited_for_and_many_share_the_threads() {
        let asked = ask([1u64, 200].map(|ms| move || std::thread::sleep(Duration::from_millis(ms))));
        assert_eq!(asked.by(Instant::now() + Duration::from_millis(60)).map(|(i, ())| i).collect::<Vec<_>>(), [0]);
        assert_eq!(asked.rest().map(|(i, ())| i).collect::<Vec<_>>(), [1]);
        let mut all: Vec<_> = ask((0..1000).map(|n| move || n * 2)).rest().collect();
        all.sort();
        assert_eq!(all, (0..1000).map(|n| (n, n * 2)).collect::<Vec<_>>());
    }
}
