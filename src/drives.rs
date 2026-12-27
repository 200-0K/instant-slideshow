//! Asking drives that may not answer: one that is asleep, or out of reach,
//! would otherwise hold up whoever asks, for as long as the system waits.

use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the drives of several folders have to answer, before what was
/// asked for goes on without.
pub const ANSWER: Duration = Duration::from_millis(500);

/// The answers to `asks`, each worked out on a thread of its own, as they
/// come: which one it is, and what it says.  They end with the last, or at
/// `deadline`; threads still waiting then are left to finish.
pub fn answers<T, F>(asks: impl IntoIterator<Item = F>, deadline: Instant) -> impl Iterator<Item = (usize, T)>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    for (i, ask) in asks.into_iter().enumerate() {
        let tx = tx.clone();
        let run = move || {
            let _ = tx.send((i, ask()));
        };
        let _ = std::thread::Builder::new().name("check".into()).spawn(run);
    }
    std::iter::from_fn(move || rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok())
}

/// `ask`'s answer, if it comes by `deadline`.
pub fn within<T: Send + 'static>(deadline: Instant, ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    answers([ask], deadline).next().map(|(_, answer)| answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_that_does_not_answer_holds_up_no_other() {
        let start = Instant::now();
        let asks = [0u64, 5, 60_000].map(|ms| move || std::thread::sleep(Duration::from_millis(ms)));
        let came: Vec<usize> = answers(asks, start + Duration::from_millis(300)).map(|(i, ())| i).collect();
        assert_eq!(came, [0, 1]);
        // All that answer have: nothing to wait for.
        assert_eq!(answers([|| 7], start + Duration::from_secs(60)).collect::<Vec<_>>(), [(0, 7)]);
        assert!(start.elapsed() < Duration::from_secs(30));
    }
}
