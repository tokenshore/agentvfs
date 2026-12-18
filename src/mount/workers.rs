//! The queue of inodes whose written content still has to be saved by the persister thread.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct QueueState {
    inos: VecDeque<u64>,
    busy: bool,
    stop: bool,
    /// Someone is waiting in [`PersistQueue::drain`]: skip the gathering delay.
    urgent: bool,
}

/// Inodes with written content waiting to be hashed and stored by the persister thread.
#[derive(Default)]
pub(crate) struct PersistQueue {
    state: Mutex<QueueState>,
    work: Condvar,
    idle: Condvar,
}

impl PersistQueue {
    /// Queue `ino`. Returns the queue length afterwards.
    pub(crate) fn push(&self, ino: u64) -> usize {
        let mut st = self.state.lock().unwrap();
        st.inos.push_back(ino);
        let n = st.inos.len();
        drop(st);
        self.work.notify_one();
        n
    }

    pub(crate) fn len(&self) -> usize {
        self.state.lock().unwrap().inos.len()
    }

    /// Next batch of inodes to save, blocking until there is one. Once the first inode is
    /// queued, waits up to `gather` for more, so saves are grouped (and a `release` that
    /// follows a `flush` is not held up by a save of the same file). `None` once stopped and
    /// empty.
    pub(crate) fn pop_batch(&self, gather: Duration) -> Option<Vec<u64>> {
        let mut st = self.state.lock().unwrap();
        st.busy = false;
        if st.inos.is_empty() {
            self.idle.notify_all();
        }
        loop {
            if !st.inos.is_empty() {
                break;
            }
            if st.stop {
                return None;
            }
            st = self.work.wait(st).unwrap();
        }
        if !st.stop && !st.urgent {
            let deadline = Instant::now() + gather;
            loop {
                let now = Instant::now();
                if now >= deadline || st.stop || st.urgent {
                    break;
                }
                st = self.work.wait_timeout(st, deadline - now).unwrap().0;
            }
        }
        st.urgent = false;
        st.busy = true;
        Some(st.inos.drain(..).collect())
    }

    /// Wait until the queue is empty and the persister is idle.
    pub(crate) fn drain(&self) {
        let mut st = self.state.lock().unwrap();
        st.urgent = true;
        self.work.notify_all();
        while !st.inos.is_empty() || st.busy {
            st = self.idle.wait(st).unwrap();
        }
    }

    pub(crate) fn stop(&self) {
        self.state.lock().unwrap().stop = true;
        self.work.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn persist_queue_drains() {
        let q = Arc::new(PersistQueue::default());
        let seen = Arc::new(AtomicUsize::new(0));
        let t = {
            let (q, seen) = (q.clone(), seen.clone());
            std::thread::spawn(move || {
                while let Some(batch) = q.pop_batch(Duration::from_millis(1)) {
                    std::thread::sleep(Duration::from_micros(50));
                    seen.fetch_add(batch.len(), Ordering::Relaxed);
                }
            })
        };
        for i in 0..100 {
            q.push(i);
        }
        q.drain();
        assert_eq!(seen.load(Ordering::Relaxed), 100);
        q.stop();
        t.join().unwrap();
    }
}
