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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// Longest a waiter sleeps before it looks at its caller's cancellation again.
const CANCELLATION_POLL: Duration = Duration::from_millis(25);

/// Longest a write waits for its turn at the `SQLite` writer slot. A caller may
/// still spend the runtime busy timeout inside `SQLite` afterwards, and
/// both have to fit the 30 s dispatch deadline.
///
/// Leaving the line early is a loss, not a retry: turns pass directly from one
/// member to the next, so a caller polling from outside rarely finds the slot
/// free. With 2 s here, acknowledgements under 60 agents took up to 24 s.
pub const SQLITE_WRITER_WAIT: Duration = Duration::from_secs(8);

/// Most turns in a row that may leave a chore to the next, see [`Turn::pass_on`].
const MAX_PASSED_ON: u32 = 15;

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
    /// How many holders in a row have passed on their chore.
    passed_on: u32,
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

impl Turn {
    /// Leave a chore that one holder can do for several to the next in line.
    ///
    /// `false` means do it now: nobody is waiting, or enough holders in a row
    /// have left it.
    pub fn pass_on(&self) -> bool {
        let mut line = self.queue.line();
        let pass = !line.waiting.is_empty() && line.passed_on < MAX_PASSED_ON;
        line.passed_on = if pass { line.passed_on + 1 } else { 0 };
        // The next holder's chore must find this count.
        drop(line);
        pass
    }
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
pub fn recovery_state(root: &Path) -> Arc<TurnQueue> {
    shared(Resource::RecoveryState, &root.to_string_lossy())
}

/// What a caller learns about work that a turn holder took along.
enum Shared<R> {
    Done(R),
    /// The holder did not get it done, so its own caller must.
    Returned,
}

struct Waiting<T, R> {
    work: T,
    thread: Thread,
    /// Its caller gave up while a turn holder had the work.
    ended: AtomicBool,
    result: Mutex<Option<Shared<R>>>,
}

impl<T, R> Waiting<T, R> {
    fn result(&self) -> MutexGuard<'_, Option<Shared<R>>> {
        self.result.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settle(&self, result: Shared<R>) {
        *self.result() = Some(result);
        self.thread.unpark();
    }

    /// Wait for the turn holder that took this work. It always settles it, if
    /// only by giving it back, so this lasts as long as the holder's own work.
    ///
    /// The first error of `keep_waiting` is kept in `ended` and shown to the
    /// holder, which can then leave this work undone.
    fn wait_until_settled<E>(
        &self,
        ended: &mut Option<E>,
        keep_waiting: &dyn Fn() -> Result<(), E>,
    ) -> Shared<R> {
        loop {
            let settled = self.result().take();
            if let Some(result) = settled {
                return result;
            }
            if ended.is_none() {
                *ended = keep_waiting().err();
            }
            if ended.is_some() {
                self.ended.store(true, Ordering::Release);
            }
            std::thread::park_timeout(CANCELLATION_POLL);
        }
    }
}

/// Work waiting for a turn at one resource. Whoever holds the turn may do all
/// of it together, so a longer line means fuller batches, not longer waits.
pub struct SharedLine<T, R> {
    waiting: Mutex<Vec<Arc<Waiting<T, R>>>>,
}

/// The shared lines of every mailbox, by database path and storage root.
pub type SharedLines<T, R> = Mutex<HashMap<(String, PathBuf), Weak<SharedLine<T, R>>>>;

/// How a wait in a [`SharedLine`] ended.
pub enum SharedTurn<'a, T, R> {
    /// A turn holder did the work along with its own.
    Done(R),
    /// The caller does its own work, by `deadline`. Without a `turn` its wait
    /// ran out, and the resource's own lock decides.
    Own {
        place: SharedPlace<'a, T, R>,
        turn: Option<Turn>,
        deadline: Instant,
    },
}

impl<T, R> Default for SharedLine<T, R> {
    fn default() -> Self {
        Self {
            waiting: Mutex::default(),
        }
    }
}

impl<T, R> SharedLine<T, R> {
    pub fn of(lines: &SharedLines<T, R>, database: &str, root: &Path) -> Arc<Self> {
        let mut lines = lines.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (database.to_owned(), root.to_path_buf());
        if let Some(line) = lines.get(&key).and_then(Weak::upgrade) {
            return line;
        }
        lines.retain(|_, line| line.strong_count() > 0);
        let line = Arc::new(Self::default());
        lines.insert(key, Arc::downgrade(&line));
        line
    }

    fn waiting(&self) -> MutexGuard<'_, Vec<Arc<Waiting<T, R>>>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn join(&self, work: T) -> SharedPlace<'_, T, R> {
        let own = Arc::new(Waiting {
            work,
            thread: std::thread::current(),
            ended: AtomicBool::new(false),
            result: Mutex::new(None),
        });
        self.waiting().push(Arc::clone(&own));
        SharedPlace { line: self, own }
    }

    /// Wait up to `limit` for a turn at `queue`, or until a turn holder has
    /// done `work`. If a holder gives it back, the wait starts over once.
    pub fn wait<E>(
        &self,
        queue: &Arc<TurnQueue>,
        work: T,
        limit: Duration,
        keep_waiting: &dyn Fn() -> Result<(), E>,
    ) -> Result<SharedTurn<'_, T, R>, E> {
        enum Interrupted<E> {
            Settled,
            Ended(E),
        }

        let mut deadline = Instant::now() + limit;
        let place = self.join(work);
        let mut ended = None;
        let waited = queue.wait(Place::Back, limit, &|| {
            let settled = place.own.result().is_some();
            if settled {
                return Err(Interrupted::Settled);
            }
            keep_waiting().map_err(Interrupted::Ended)
        });
        let mut turn = match waited {
            Ok(turn) => turn,
            Err(Interrupted::Settled) => None,
            Err(Interrupted::Ended(error)) => {
                ended = Some(error);
                None
            }
        };
        if !place.leave() {
            match place.own.wait_until_settled(&mut ended, keep_waiting) {
                Shared::Done(result) => return Ok(SharedTurn::Done(result)),
                // The time went into someone else's refused work.
                Shared::Returned => deadline = Instant::now() + limit,
            }
        }
        if let Some(error) = ended {
            return Err(error);
        }
        if turn.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            turn = queue.wait(Place::Back, remaining, keep_waiting)?;
        }
        Ok(SharedTurn::Own {
            place,
            turn,
            deadline,
        })
    }

    /// Take along up to `limit` pieces of work, longest waiting first. Without
    /// a turn there are none: another thread may be taking them.
    pub fn take(&self, turn: Option<&Turn>, limit: usize) -> TakenWork<T, R> {
        if turn.is_none() {
            return TakenWork(Vec::new());
        }
        let mut waiting = self.waiting();
        let count = waiting.len().min(limit);
        TakenWork(waiting.drain(..count).collect())
    }

    #[cfg(test)]
    pub fn waiters(&self) -> usize {
        self.waiting().len()
    }
}

/// A caller's place in a [`SharedLine`]. Dropping it, also during a panic,
/// tells a turn holder that nobody waits for the work any more.
pub struct SharedPlace<'a, T, R> {
    line: &'a SharedLine<T, R>,
    own: Arc<Waiting<T, R>>,
}

impl<T, R> SharedPlace<'_, T, R> {
    pub fn work(&self) -> &T {
        &self.own.work
    }

    /// Leave the line. `false` means a turn holder has taken the work.
    fn leave(&self) -> bool {
        let mut waiting = self.line.waiting();
        let position = waiting.iter().position(|work| Arc::ptr_eq(work, &self.own));
        let left = position.map(|index| waiting.remove(index));
        drop(waiting);
        left.is_some()
    }

    #[cfg(test)]
    pub fn give_up(&self) {
        self.own.ended.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub fn was_returned(&self) -> bool {
        matches!(*self.own.result(), Some(Shared::Returned))
    }
}

impl<T, R> Drop for SharedPlace<'_, T, R> {
    fn drop(&mut self) {
        if !self.leave() {
            self.own.ended.store(true, Ordering::Release);
        }
    }
}

/// Work taken from a [`SharedLine`]. What is not settled by the time this is
/// dropped, also during a panic, goes back to its own callers.
pub struct TakenWork<T, R>(Vec<Arc<Waiting<T, R>>>);

impl<T, R> TakenWork<T, R> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn works(&self) -> impl Iterator<Item = &T> {
        self.0.iter().map(|waiting| &waiting.work)
    }

    /// Whether one of the callers has given up since.
    pub fn any_ended(&self) -> bool {
        self.0
            .iter()
            .any(|waiting| waiting.ended.load(Ordering::Acquire))
    }

    /// Report the results, in the order of [`Self::works`]. Work without one
    /// goes back to its caller.
    pub fn settle(mut self, results: impl IntoIterator<Item = R>) {
        let mut results = results.into_iter();
        self.0.retain(|waiting| {
            let Some(result) = results.next() else {
                return true;
            };
            waiting.settle(Shared::Done(result));
            false
        });
    }
}

impl<T, R> Drop for TakenWork<T, R> {
    fn drop(&mut self) {
        for waiting in &self.0 {
            waiting.settle(Shared::Returned);
        }
    }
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
    fn a_chore_is_passed_on_while_somebody_waits_but_not_forever() {
        let queue = Arc::new(TurnQueue::default());
        let Ok(first) = queue.wait(Place::Back, LONG, &live);
        let first = first.unwrap();
        assert!(!first.pass_on(), "nobody else could do it");

        let in_line = Arc::clone(&queue);
        let second = std::thread::spawn(move || {
            let Ok(turn) = in_line.wait(Place::Back, LONG, &live);
            turn.unwrap().pass_on()
        });
        until("a second member", || queue.waiters() == 1);
        for round in ["first", "second"] {
            for passed in 0..MAX_PASSED_ON {
                assert!(first.pass_on(), "{round} round, passed on {passed} times");
            }
            assert!(!first.pass_on(), "{round} round: it is due");
        }
        // The count belongs to the line, not to one turn.
        assert!(first.pass_on());
        assert_eq!(queue.line().passed_on, 1);
        drop(first);
        assert!(!second.join().unwrap(), "the last in line does it");
        assert_eq!(queue.line().passed_on, 0);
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
            &recovery_state(Path::new("/turns/a.sqlite3"))
        ));
    }
}
