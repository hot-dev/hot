//! Threads for the branches of `parallel` flows and the workers of `pmap`.
//!
//! Starting and ending a thread costs far more than a small branch does, so a
//! thread that finished its branch waits a while for the next one. The threads
//! runs start on (tokio's blocking pool) are reused the same way.
//!
//! [`spawn`] never queues a branch: when no thread waits, it starts one. A
//! branch can wait for branches of its own, which would never run if they
//! queued behind it. The callers bound how many run at once.
//!
//! A thread takes branches of different runs, and of different tenants, so
//! nothing a branch sets for its run may stay behind. Its registries, run
//! slot, Tokio context and VM are in guards and values its body owns, and go
//! when the body returns; the values the emitter kept go with the VM. What
//! the JIT's last compile left stays, as on tokio's threads, until the next
//! one clears it. A branch that panicked can have skipped a restore, so its
//! thread ends with it. So does the thread of one that recursed deeply, which
//! would hold on to the stack it used.

use super::jit::VM_THREAD_STACK_SIZE;
use super::limits::StackMark;
use super::vm::DEFAULT_ENGINE_THREADS;
use parking_lot::{Condvar, Mutex};
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

/// How long a thread waits for another branch before it ends, as long as
/// tokio's blocking threads do.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// How many threads may wait at once: what the CPUs can run, or one flow asks
/// for. One that finds this many waiting ends.
static MAX_WAITING: LazyLock<usize> = LazyLock::new(|| {
    thread::available_parallelism()
        .map_or(0, usize::from)
        .max(DEFAULT_ENGINE_THREADS)
});

/// How much stack a waiting thread may have used. Starting a thread costs
/// less than using more did.
const MAX_KEPT_STACK: u64 = 1024 * 1024;

/// How long a waiting thread's last branch may have run. Starting a thread
/// costs a tenth of that. When there is more to run than there are CPUs, macOS
/// gives a new thread more of them than one that has been running, so the
/// long branches of a flow would end later on threads that waited.
const MAX_KEPT_RUN: Duration = Duration::from_millis(1);

/// The threads waiting for a branch, the last to have started waiting at the
/// end. It is the first to get one, so threads beyond the usual load time out.
static WAITING: Mutex<Vec<Arc<Waiting>>> = Mutex::new(Vec::new());

thread_local! {
    /// Whether this thread ends with its branch (see [`end_with_branch`]).
    static ENDS_WITH_BRANCH: Cell<bool> = const { Cell::new(false) };
}

struct Branch {
    body: Box<dyn FnOnce() + Send>,
    outcome: Arc<Outcome>,
}

#[derive(Default)]
struct Outcome {
    result: Mutex<Option<thread::Result<()>>>,
    done: Condvar,
}

/// A thread waiting for a branch, and the branch it is given.
#[derive(Default)]
struct Waiting {
    branch: Mutex<Option<Branch>>,
    given: Condvar,
}

/// A started branch, as `std::thread::JoinHandle` is a started thread.
pub(crate) struct BranchHandle(Arc<Outcome>);

impl BranchHandle {
    /// Wait until the branch is done: an `Err` holds the panic it ended with.
    pub(crate) fn join(self) -> thread::Result<()> {
        let mut result = self.0.result.lock();
        loop {
            if let Some(result) = result.take() {
                return result;
            }
            self.0.done.wait(&mut result);
        }
    }
}

/// Run `body` on a thread of its own, with a stack of [`VM_THREAD_STACK_SIZE`].
pub(crate) fn spawn(body: impl FnOnce() + Send + 'static) -> std::io::Result<BranchHandle> {
    let outcome = Arc::new(Outcome::default());
    let branch = Branch {
        body: Box::new(body),
        outcome: Arc::clone(&outcome),
    };
    let waiting = WAITING.lock().pop();
    match waiting {
        Some(waiting) => {
            *waiting.branch.lock() = Some(branch);
            waiting.given.notify_one();
        }
        None => {
            thread::Builder::new()
                .name("hot-branch".to_string())
                .stack_size(VM_THREAD_STACK_SIZE)
                .spawn(move || run_branches(branch))?;
        }
    }
    Ok(BranchHandle(outcome))
}

/// End the current thread with the branch it runs, for a body that caught a
/// panic itself.
pub(crate) fn end_with_branch() {
    ENDS_WITH_BRANCH.set(true);
}

fn run_branches(mut branch: Branch) {
    let waiting = Arc::new(Waiting::default());
    let kept_stack = StackMark::set(MAX_KEPT_STACK);
    loop {
        let Branch { body, outcome } = branch;
        let started = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(body));
        // Before the outcome is out: the caller may start another flow at once.
        let waits = result.is_ok()
            && !ENDS_WITH_BRANCH.get()
            && started.elapsed() < MAX_KEPT_RUN
            && kept_stack.as_ref().is_some_and(|mark| !mark.passed())
            && start_waiting(&waiting);
        *outcome.result.lock() = Some(result);
        outcome.done.notify_one();
        drop(outcome);
        if !waits {
            return;
        }
        match next_branch(&waiting) {
            Some(next) => branch = next,
            None => return,
        }
    }
}

fn start_waiting(thread: &Arc<Waiting>) -> bool {
    let mut waiting = WAITING.lock();
    if waiting.len() >= *MAX_WAITING {
        return false;
    }
    waiting.push(Arc::clone(thread));
    true
}

/// The branch the waiting `thread` is given, or `None` when none came.
fn next_branch(thread: &Arc<Waiting>) -> Option<Branch> {
    let mut branch = thread.branch.lock();
    loop {
        if let Some(branch) = branch.take() {
            return Some(branch);
        }
        if thread.given.wait_for(&mut branch, KEEP_ALIVE).timed_out() && branch.is_none() {
            // Not in the list: `spawn` took this thread, and its branch is
            // about to arrive.
            let mut waiting = WAITING.lock();
            if let Some(at) = waiting.iter().position(|other| Arc::ptr_eq(other, thread)) {
                waiting.remove(at);
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::thread::ThreadId;

    /// Runs `body` as a branch, and says on which thread.
    fn run_on(body: impl FnOnce() + Send + 'static) -> (ThreadId, thread::Result<()>) {
        let ran_on = Arc::new(Mutex::new(None));
        let here = Arc::clone(&ran_on);
        let handle = spawn(move || {
            *here.lock() = Some(thread::current().id());
            body();
        });
        let result = handle.expect("starts").join();
        let ran_on = ran_on.lock().expect("ran");
        (ran_on, result)
    }

    // The threads are the process's, so other tests' branches run on them too.
    // A thread's id is never given out again.

    #[test]
    fn a_thread_runs_one_branch_after_another() {
        let threads: HashSet<ThreadId> = (0..200).map(|_| run_on(|| ()).0).collect();
        assert!(threads.len() < 200, "each branch started a thread");
        assert!(!threads.contains(&thread::current().id()));
    }

    #[test]
    fn a_panic_reaches_the_caller_and_ends_the_thread() {
        let (panicked, result) = run_on(|| panic!("branch panic"));
        let payload = result.expect_err("panicked");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"branch panic"));
        let (caught, result) = run_on(end_with_branch);
        assert!(result.is_ok());
        for _ in 0..200 {
            let (thread, result) = run_on(|| ());
            assert!(result.is_ok());
            assert!(thread != panicked && thread != caught);
        }
    }

    #[test]
    fn a_long_branch_ends_its_thread() {
        let (long, _) = run_on(|| thread::sleep(MAX_KEPT_RUN));
        for _ in 0..200 {
            assert!(
                run_on(|| ()).0 != long,
                "a thread waited after a long branch"
            );
        }
    }

    #[test]
    fn branches_wait_for_branches_of_their_own() {
        fn tree(depth: usize) {
            if depth > 0 {
                let branches: Vec<_> = (0..2).map(|_| spawn(move || tree(depth - 1))).collect();
                for branch in branches {
                    branch.expect("starts").join().expect("no panic");
                }
            }
        }
        for _ in 0..20 {
            tree(5);
        }
    }

    #[test]
    fn a_deep_branch_has_a_vm_thread_stack_and_ends_its_thread() {
        fn descend(left: usize) -> u8 {
            let frame = std::hint::black_box([1u8; 1024]);
            if left == 0 {
                return frame[0];
            }
            descend(left - 1).max(frame[left % frame.len()])
        }
        // More than a thread has by default.
        let (deep, result) = run_on(|| assert_eq!(descend(4 * 1024), 1));
        assert!(result.is_ok());
        for _ in 0..200 {
            assert!(run_on(|| ()).0 != deep, "a deep thread waited");
        }
    }
}
