use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Whether a run has made more calls than its emitter records, and how many
/// since. Shared by the emitter and the VMs that run the run's code.
///
/// An emitter can only drop a call's events once they are built, which costs
/// far more than the call. So once the cap is passed the VMs build none, and
/// count the calls instead, each in a [`CallCounter`] of its own.
#[derive(Default)]
pub struct CallCap {
    passed: AtomicBool,
    counts: Mutex<CallCounts>,
}

#[derive(Default)]
struct CallCounts {
    /// The calls of the counters that are gone.
    finished: u64,
    live: Vec<Arc<AtomicU64>>,
}

impl CallCap {
    pub fn is_passed(&self) -> bool {
        self.passed.load(Ordering::Relaxed)
    }

    pub fn pass(&self) {
        self.passed.store(true, Ordering::Relaxed);
    }

    /// The calls counted so far, by every counter this cap has given out.
    pub fn counted(&self) -> u64 {
        let counts = self.counts();
        let live = counts
            .live
            .iter()
            .map(|count| count.load(Ordering::Relaxed));
        counts.finished + live.sum::<u64>()
    }

    fn counts(&self) -> MutexGuard<'_, CallCounts> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One VM's count of the calls it made past its run's cap. Only the thread
/// running that VM adds to it, so adding needs no atomic read-modify-write;
/// the emitter can read it at any time, even from a VM that never returns.
pub struct CallCounter {
    cap: Arc<CallCap>,
    count: Arc<AtomicU64>,
}

impl CallCounter {
    pub fn new(cap: Arc<CallCap>) -> Self {
        let count = Arc::new(AtomicU64::new(0));
        cap.counts().live.push(Arc::clone(&count));
        Self { cap, count }
    }

    pub fn add_one(&self) {
        let count = self.count.load(Ordering::Relaxed);
        self.count.store(count + 1, Ordering::Relaxed);
    }

    /// The count itself, for compiled code to add the calls it makes to.
    pub fn count(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.count)
    }
}

impl Drop for CallCounter {
    fn drop(&mut self) {
        let mut counts = self.cap.counts();
        counts.finished += self.count.load(Ordering::Relaxed);
        counts.live.retain(|count| !Arc::ptr_eq(count, &self.count));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cap_counts_live_and_finished_counters() {
        let cap = Arc::new(CallCap::default());
        assert!(!cap.is_passed());
        cap.pass();
        assert!(cap.is_passed());
        assert_eq!(cap.counted(), 0);

        let own = CallCounter::new(Arc::clone(&cap));
        own.add_one();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let branch = CallCounter::new(Arc::clone(&cap));
                    for _ in 0..1000 {
                        branch.add_one();
                    }
                });
            }
        });
        assert_eq!(cap.counted(), 4001, "a finished VM's calls still count");
        assert_eq!(cap.counts().live.len(), 1);
        own.add_one();
        assert_eq!(cap.counted(), 4002, "a running VM's calls count as made");
        drop(own);
        assert_eq!(cap.counted(), 4002);
    }
}
