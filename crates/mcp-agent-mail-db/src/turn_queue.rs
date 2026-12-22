//! First-come-first-served turns at a resource that only polling can wait for.
//!
//! `SQLite`'s writer slot and the recovery-state file lock have no waiting
//! line: a loser sleeps and tries again, and whoever polls at the right moment
//! wins. Under a 60-agent load the writer slot was busy 81% of the time, so a
//! send that refused to wait succeeded in about one attempt in five and then
//! slept for up to 3 s between attempts (br-kp1in.13).
//!
//! A turn is advisory. It orders the threads of this process; the resource's
//! own lock still decides, so other processes and callers that take no turn
//! stay safe. Every wait is bounded, and a caller whose wait ran out goes on to
//! the resource itself, so a forgotten turn can delay work but never block it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// Longest a waiter sleeps before it looks at its caller's cancellation again.
const CANCELLATION_POLL: Duration = Duration::from_millis(25);

/// Longest a write waits for its turn at the `SQLite` writer slot. A caller may
/// still spend the runtime busy timeout (20 s) inside `SQLite` afterwards, and
/// both have to fit the 30 s dispatch deadline.
pub const SQLITE_WRITER_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Resource {
    SqliteWriter,
    RecoveryState,
}

/// Where a waiter joins the line.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Back,
    /// For a caller that makes others wait on something else in the meantime.
    Front,
}

#[derive(Default)]
struct Line {
    next_ticket: u64,
    holder: Option<u64>,
    waiting: VecDeque<(u64, Thread)>,
}

/// One waiting line. A release hands the turn straight to the next waiter, so
/// nobody can overtake it between the two.
#[derive(Default)]
pub struct TurnQueue {
    line: Mutex<Line>,
}

/// A place in the line and, once [`TurnQueue::wait`] has returned it, the turn
/// itself. Dropping it gives up either one, including during a panic.
pub struct Turn {
    queue: Arc<TurnQueue>,
    ticket: u64,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let next = {
            let mut line = self.queue.line();
            if line.holder == Some(self.ticket) {
                let next = line.waiting.pop_front();
                line.holder = next.as_ref().map(|(ticket, _)| *ticket);
                next
            } else {
                line.waiting.retain(|(ticket, _)| *ticket != self.ticket);
                None
            }
        };
        if let Some((_, thread)) = next {
            thread.unpark();
        }
    }
}

impl TurnQueue {
    fn line(&self) -> MutexGuard<'_, Line> {
        // Every update leaves the line consistent before it can panic.
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait up to `limit` for a turn. `None` means the wait ran out.
    ///
    /// `keep_waiting` is asked before every sleep and its error ends the wait.
    pub fn wait<E>(
        self: &Arc<Self>,
        place: Place,
        limit: Duration,
        keep_waiting: &dyn Fn() -> Result<(), E>,
    ) -> Result<Option<Turn>, E> {
        let (turn, mut held) = {
            let mut line = self.line();
            let ticket = line.next_ticket;
            line.next_ticket += 1;
            let free = line.holder.is_none();
            if free {
                line.holder = Some(ticket);
            } else {
                let waiter = (ticket, std::thread::current());
                match place {
                    Place::Back => line.waiting.push_back(waiter),
                    Place::Front => line.waiting.push_front(waiter),
                }
            }
            drop(line);
            let queue = Arc::clone(self);
            (Turn { queue, ticket }, free)
        };
        let deadline = Instant::now() + limit;
        while !held {
            keep_waiting()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            std::thread::park_timeout(remaining.min(CANCELLATION_POLL));
            held = self.line().holder == Some(turn.ticket);
        }
        Ok(Some(turn))
    }

    #[cfg(test)]
    pub fn waiters(&self) -> usize {
        self.line().waiting.len()
    }
}

fn shared(resource: Resource, name: &str) -> Arc<TurnQueue> {
    type Queues = HashMap<(Resource, String), Weak<TurnQueue>>;
    static QUEUES: OnceLock<Mutex<Queues>> = OnceLock::new();

    let mut queues = QUEUES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let key = (resource, name.to_owned());
    if let Some(queue) = queues.get(&key).and_then(Weak::upgrade) {
        return queue;
    }
    // Nobody holds or awaits a turn there, so a new line loses nothing.
    queues.retain(|_, queue| queue.strong_count() > 0);
    let queue = Arc::new(TurnQueue::default());
    queues.insert(key, Arc::downgrade(&queue));
    queue
}

/// The line for the writer slot of the database at `path`; an in-memory
/// database has no other writer. Two spellings of one path get two lines, whose
/// members then compete inside `SQLite` as everyone did before.
pub fn sqlite_writer(path: &str) -> Option<Arc<TurnQueue>> {
    (!path.is_empty() && path != ":memory:").then(|| shared(Resource::SqliteWriter, path))
}

/// The line for the recovery-state lock under `root`.
///
/// Take this turn before a turn at the writer slot, never while holding one:
/// the lock is held across archive writes, and the writer slot must not be.
pub fn recovery_state(root: &std::path::Path) -> Arc<TurnQueue> {
    shared(Resource::RecoveryState, &root.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::mpsc;

    const LONG: Duration = Duration::from_secs(20);

    #[allow(clippy::unnecessary_wraps)] // the signature a wait calls
    fn live() -> Result<(), Infallible> {
        Ok(())
    }

    fn until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + LONG;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn turns_follow_arrival_order_and_the_front_place_goes_next() {
        let queue = Arc::new(TurnQueue::default());
        let Ok(first) = queue.wait(Place::Back, LONG, &live);
        let first = first.expect("a free line gives the turn at once");
        let (served, order) = mpsc::channel();
        let mut threads = Vec::new();
        for (index, (name, place)) in [
            ("second", Place::Back),
            ("third", Place::Back),
            ("urgent", Place::Front),
        ]
        .into_iter()
        .enumerate()
        {
            let queue_for_thread = Arc::clone(&queue);
            let served = served.clone();
            threads.push(std::thread::spawn(move || {
                let Ok(turn) = queue_for_thread.wait(place, LONG, &live);
                let turn = turn.expect("the turn arrives within the wait");
                served.send(name).unwrap();
                drop(turn);
            }));
            // Arrival order is the subject, so let each one join the line.
            until("the waiter to join", || queue.waiters() == index + 1);
        }
        assert!(order.try_recv().is_err(), "the first turn is still held");
        drop(first);
        for thread in threads {
            thread.join().unwrap();
        }
        let observed: Vec<_> = order.try_iter().collect();
        assert_eq!(observed, ["urgent", "second", "third"]);
        assert!(queue.line().holder.is_none());
    }

    #[test]
    fn a_wait_that_ends_early_gives_up_its_place() {
        let queue = Arc::new(TurnQueue::default());
        let Ok(held) = queue.wait(Place::Back, LONG, &live);
        let held = held.unwrap();

        let Ok(timed_out) = queue.wait(Place::Back, Duration::from_millis(30), &live);
        assert!(timed_out.is_none());
        assert_eq!(queue.waiters(), 0);

        let cancelled = queue.wait(Place::Back, LONG, &|| Err("cancelled"));
        assert!(matches!(cancelled, Err("cancelled")));
        assert_eq!(queue.waiters(), 0);

        let panicking = Arc::clone(&queue);
        std::thread::spawn(move || {
            let _ = panicking.wait::<Infallible>(Place::Front, LONG, &|| panic!("caller failed"));
        })
        .join()
        .expect_err("the callback panics while waiting");
        assert_eq!(queue.waiters(), 0);

        // None of the three may have been handed the turn, or it is lost.
        drop(held);
        let Ok(next) = queue.wait(Place::Back, Duration::ZERO, &live);
        assert!(next.is_some());
    }

    #[test]
    fn one_line_per_resource_and_path() {
        assert!(sqlite_writer(":memory:").is_none());
        let writer = sqlite_writer("/turns/a.sqlite3").unwrap();
        assert!(Arc::ptr_eq(
            &writer,
            &sqlite_writer("/turns/a.sqlite3").unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &writer,
            &sqlite_writer("/turns/b.sqlite3").unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &writer,
            &recovery_state(std::path::Path::new("/turns/a.sqlite3"))
        ));
    }
}
