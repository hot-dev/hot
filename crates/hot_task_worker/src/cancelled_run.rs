//! How the run of a cancelled code task ends.

use hot::lang::emitter::{CallCap, EngineEvent, EngineEventEmitter};
use hot::val;
use hot::val::Val;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

/// Records the run of a cancelled task as cancelled, whatever end its program
/// came to. To the program, a cancel is the error "Execution cancelled".
pub(crate) struct CancelledRunEmitter {
    pub(crate) inner: Arc<dyn EngineEventEmitter>,
    pub(crate) run_id: Uuid,
    /// Set before the program is told to stop.
    pub(crate) cancelled: Arc<AtomicBool>,
}

impl EngineEventEmitter for CancelledRunEmitter {
    fn emit(&self, event: EngineEvent) {
        let ends = matches!(event.event_type.as_str(), "run:stop" | "run:fail")
            && event.execution_context.run_id == self.run_id;
        if ends && self.cancelled.load(Ordering::Acquire) {
            let cancellation = val!({
                "$type": "::hot::run/Cancellation",
                "$val": {"msg": "Task cancelled", "data": Val::Null},
            });
            self.inner.emit(EngineEvent::run_cancel(
                &event.execution_context,
                cancellation,
            ));
        } else {
            self.inner.emit(event);
        }
    }

    fn flush(&self) -> Result<(), String> {
        self.inner.flush()
    }

    fn flush_async(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_async()
    }

    fn flush_run(
        &self,
        run_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.flush_run(run_id)
    }

    fn wait_run_start_published(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.inner.wait_run_start_published()
    }

    fn call_cap(&self, run_id: Uuid) -> Option<Arc<CallCap>> {
        self.inner.call_cap(run_id)
    }

    fn shutdown(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.shutdown()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hot::lang::event::ExecutionContext;

    #[test]
    fn only_a_cancelled_tasks_own_run_ends_as_cancelled() {
        #[derive(Default)]
        struct Collect(std::sync::Mutex<Vec<String>>);
        impl EngineEventEmitter for Collect {
            fn emit(&self, event: EngineEvent) {
                self.0.lock().unwrap().push(event.event_type);
            }
            fn call_cap(&self, _run_id: Uuid) -> Option<Arc<CallCap>> {
                Some(Arc::default())
            }
        }
        let context = |run_id| {
            let task = hot::db::run::RunType::Task.as_id();
            ExecutionContext::new(run_id, Uuid::now_v7(), task, None, None, None, None)
        };
        let (own, other) = (context(Uuid::now_v7()), context(Uuid::now_v7()));
        let collected = Arc::new(Collect::default());
        let cancelled = Arc::new(AtomicBool::new(false));
        let emitter = CancelledRunEmitter {
            inner: collected.clone(),
            run_id: own.run_id,
            cancelled: Arc::clone(&cancelled),
        };
        assert!(emitter.call_cap(own.run_id).is_some());
        let failure = || Val::from("Execution cancelled");
        emitter.emit(EngineEvent::run_fail(&own, failure()));
        cancelled.store(true, Ordering::Release);
        emitter.emit(EngineEvent::run_fail(&own, failure()));
        emitter.emit(EngineEvent::run_stop(&own, Val::Null));
        emitter.emit(EngineEvent::run_fail(&other, failure()));
        assert_eq!(
            *collected.0.lock().unwrap(),
            ["run:fail", "run:cancel", "run:cancel", "run:fail"]
        );
    }
}
