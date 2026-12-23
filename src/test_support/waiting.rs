//! Waiting for a slot of a full pool, with at most one thread per process and
//! one process at a time looking for a free slot.

use core::time::Duration;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

use super::{Pool, TestDbError};

/// How long the process whose turn it is waits before it tries the slots
/// again.
const RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// A locked slot, its index and the lock file.
type Slot = (usize, File);

/// A lease of this process waiting for a slot.
struct Waiting {
    /// The thread the lease blocks, which waits for one lease at a time.
    thread: ThreadId,
    /// Hands the lease its slot.
    sender: Sender<Slot>,
}

/// The waiting leases of this process by pool directory and size, oldest
/// first. A pool has an entry exactly while a thread runs [`Pool::serve`].
type Queues = BTreeMap<(Arc<Path>, usize), VecDeque<Waiting>>;

/// The queues of this process.
static QUEUES: Mutex<Queues> = Mutex::new(BTreeMap::new());

/// Locks [`QUEUES`], which no panic leaves half changed.
fn queues() -> MutexGuard<'static, Queues> {
    QUEUES.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pool {
    /// The key of this pool in [`QUEUES`].
    fn queue_key(&self) -> (Arc<Path>, usize) {
        (Arc::clone(&self.root), self.size.get())
    }

    /// The lock file held by the process whose turn it is to look for a free
    /// slot. Pools of different sizes wait for different slots, so each size
    /// has its own.
    pub(super) fn turn_file(&self) -> String {
        format!("waiting-{}.lock", self.size)
    }

    /// Whether a lease of this process waits for a slot.
    pub(super) fn has_waiting(&self) -> bool {
        queues()
            .get(&self.queue_key())
            .is_some_and(|waiting| !waiting.is_empty())
    }

    /// Queues behind the waiting leases of this process for the next free
    /// slot, for at most the lease timeout.
    pub(super) fn wait_for_slot(&self) -> Result<Slot, TestDbError> {
        let (sender, receiver) = mpsc::channel();
        let waiting = Waiting {
            thread: std::thread::current().id(),
            sender,
        };
        let mut queues = queues();
        if let Some(queue) = queues.get_mut(&self.queue_key()) {
            queue.push_back(waiting);
        } else {
            let pool = self.clone();
            std::thread::spawn(move || pool.serve());
            queues.insert(self.queue_key(), VecDeque::from([waiting]));
        }
        drop(queues);
        self.receive(&receiver)
    }

    /// Receives the slot granted to the calling thread's lease, which leaves
    /// the queue when none comes within the lease timeout.
    fn receive(&self, receiver: &Receiver<Slot>) -> Result<Slot, TestDbError> {
        match receiver.recv_timeout(self.lease_timeout) {
            Ok(slot) => Ok(slot),
            Err(RecvTimeoutError::Disconnected) => Err(TestDbError::Unlockable {
                directory: Arc::clone(&self.root),
            }),
            Err(RecvTimeoutError::Timeout) => {
                let mut queues = queues();
                let thread = std::thread::current().id();
                let queue = queues.get_mut(&self.queue_key());
                let _ = queue.map(|queue| queue.retain(|waiting| waiting.thread != thread));
                // Grants happen under the same mutex, so one that beat this removal is here.
                receiver.try_recv().map_err(|_| TestDbError::Timeout {
                    directory: Arc::clone(&self.root),
                    waited: self.lease_timeout,
                })
            }
        }
    }

    /// Grants slots to the waiting leases of this process until none is left.
    /// When a lock file fails, the leases still waiting get
    /// [`TestDbError::Unlockable`].
    fn serve(&self) {
        loop {
            let mut queues = queues();
            if queues.get(&self.queue_key()).is_none_or(VecDeque::is_empty) {
                queues.remove(&self.queue_key());
                return;
            }
            drop(queues);
            if self.serve_one().is_none() {
                self::queues().remove(&self.queue_key());
                return;
            }
        }
    }

    /// Waits for this process's turn, then for a free slot, and hands it to
    /// the oldest waiting lease. Ends early once no lease waits, and returns
    /// `None` when a lock file cannot be opened or the turn cannot be locked.
    fn serve_one(&self) -> Option<()> {
        let turn = self.open_lock(&self.turn_file()).ok()?;
        turn.lock().ok()?;
        let mut slots = (0..self.size.get())
            .map(|index| Some((index, self.open_lock(&Self::slot_file(index)).ok()?)))
            .collect::<Option<Vec<Slot>>>()?;
        while self.has_waiting() {
            if let Some(free) = slots.iter().position(|(_, lock)| lock.try_lock().is_ok()) {
                let slot = slots.swap_remove(free);
                let mut queues = queues();
                let oldest = queues
                    .get_mut(&self.queue_key())
                    .and_then(VecDeque::pop_front);
                // A slot nobody waits for any more unlocks as it drops.
                let _ = oldest.map(|waiting| waiting.sender.send(slot));
                break;
            }
            // No portable call waits for any one of several file locks, and a killed holder sends no other signal.
            std::thread::sleep(RETRY_INTERVAL);
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Pool, TestDbError, VecDeque, Waiting, mpsc, queues};
    use crate::test_support::ClusterSource;
    use core::num::NonZeroUsize;
    use core::time::Duration;
    use std::path::Path;

    /// A pool of one slot under `dir`, which exists and starts no cluster.
    fn pool(dir: &Path) -> Pool {
        let pool = Pool::new(
            ClusterSource::Native {
                bin: dir.join("missing"),
            },
            dir,
            NonZeroUsize::MIN,
        );
        std::fs::create_dir_all(&pool.root).expect("the pool directory");
        pool
    }

    #[test]
    fn a_waiting_lock_that_cannot_be_opened_is_reported() {
        let dir = tempfile::tempdir().expect("a directory");
        let pool = pool(dir.path());
        std::fs::create_dir(pool.root.join(pool.turn_file())).expect("a directory as lock file");
        let refused = pool.lock_slot();
        assert!(
            matches!(
                refused,
                Err(TestDbError::Io {
                    action: "opening",
                    ..
                })
            ),
            "{refused:?}"
        );
        let waited = pool.wait_for_slot();
        assert!(
            matches!(waited, Err(TestDbError::Unlockable { .. })),
            "{waited:?}"
        );
        assert!(!pool.has_waiting(), "a failed wait left its lease queued");
    }

    #[test]
    fn a_slot_lock_that_cannot_be_opened_ends_the_wait() {
        let dir = tempfile::tempdir().expect("a directory");
        let pool = pool(dir.path());
        std::fs::create_dir(pool.root.join("slot-0.lock")).expect("a directory as lock file");
        let waited = pool.wait_for_slot();
        assert!(
            matches!(waited, Err(TestDbError::Unlockable { .. })),
            "{waited:?}"
        );
    }

    #[test]
    fn waiting_leases_of_a_process_are_granted_oldest_first() {
        let dir = tempfile::tempdir().expect("a directory");
        let pool = pool(dir.path());
        let held = pool.lock_slot().expect("the only slot");
        let (sender, granted) = mpsc::channel();
        let queue = (0..3)
            .map(|order| {
                let (slot_sender, slot) = mpsc::channel();
                let sender = sender.clone();
                let waiter = std::thread::spawn(move || {
                    let slot = slot.recv().expect("a slot");
                    sender.send(order).expect("the order is recorded");
                    drop(slot);
                });
                Waiting {
                    thread: waiter.thread().id(),
                    sender: slot_sender,
                }
            })
            .collect::<VecDeque<_>>();
        queues().insert(pool.queue_key(), queue);
        drop(held);
        pool.serve();
        drop(sender);
        assert_eq!(granted.iter().collect::<Vec<i32>>(), [0, 1, 2]);
    }

    #[test]
    fn a_lease_that_timed_out_takes_no_slot() {
        let dir = tempfile::tempdir().expect("a directory");
        let pool = pool(dir.path()).with_lease_timeout(Duration::from_millis(20));
        let held = pool.lock_slot().expect("the only slot");
        let refused = pool.lock_slot();
        assert!(
            matches!(refused, Err(TestDbError::Timeout { .. })),
            "{refused:?}"
        );
        drop(held);
        let free = pool.with_lease_timeout(Duration::from_mins(1)).lock_slot();
        assert!(free.is_ok(), "the released slot stays taken: {free:?}");
    }
}
