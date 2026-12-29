//! Cancellation is a user-visible terminal state, not proof of runtime exit.
//! Reservations survive it until the owning runtime confirms termination, or
//! until long after the task's deadline when nothing shows it still running.

use super::{CONTAINER_KILL_TIMEOUT, DB_CALL_TIMEOUT, box_room_changed, executor, shutdown};
use chrono::{DateTime, Utc};
use hot::db::{DatabasePool, DatabaseScope, Env, Task, TaskStatus};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use uuid::Uuid;

/// How long after a cancelled container's deadline (its start plus its
/// timeout) its reservation is released without proof that it stopped. A
/// working runtime stops a container at its timeout, so one that nothing
/// shows running this long after has lost its host or its worker.
const UNCONFIRMED_RELEASE_GRACE: chrono::Duration = chrono::Duration::minutes(15);

/// The containers of cancelled tasks this worker's runtime has shown, by task,
/// until their quota is settled. One that was here and no longer is has
/// stopped. One never seen here says nothing: it may run on another host.
static SEEN_HERE: LazyLock<Mutex<HashMap<Uuid, String>>> = LazyLock::new(Default::default);

/// Remember that this worker's runtime had a container of a task, also when
/// the database can't say yet whether the task was cancelled: [`reap`] forgets
/// it once it knows that it wasn't.
pub(super) fn remember_here(task_id: Uuid, container_id: &str) {
    SEEN_HERE.lock().insert(task_id, container_id.to_owned());
}

/// What a runtime says about a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RuntimeState {
    Stopped,
    Running,
    /// The runtime didn't answer.
    Unknown,
}

fn state(result: Result<Option<i64>, executor::ExecutorError>) -> RuntimeState {
    match result {
        Ok(Some(_)) | Err(executor::ExecutorError::ContainerNotFound(_)) => RuntimeState::Stopped,
        Ok(None) => RuntimeState::Running,
        Err(_) => RuntimeState::Unknown,
    }
}

fn supports_inspect_status(executor: &executor::BoxExecutor) -> bool {
    match executor {
        executor::BoxExecutor::Docker(_) => true,
        #[cfg(all(target_os = "linux", feature = "kata"))]
        executor::BoxExecutor::Kata(_) => false,
    }
}

/// Resolve post-cleanup state for a reaped container. When the backend does not
/// support `inspect_status` (Kata), confirming that no local container remains
/// labelled for the task proves termination: a box that may still run keeps
/// its container record.
fn resolve_reaped_state(
    inspect_supported: bool,
    inspect_state: RuntimeState,
    no_local: bool,
) -> RuntimeState {
    if inspect_supported {
        inspect_state
    } else if no_local {
        RuntimeState::Stopped
    } else {
        RuntimeState::Unknown
    }
}

pub(super) async fn runtime_state(
    executor: &executor::BoxExecutor,
    container_id: &str,
) -> RuntimeState {
    match tokio::time::timeout(DB_CALL_TIMEOUT, executor.inspect_status(container_id)).await {
        Ok(result) => state(result),
        Err(_) => RuntimeState::Unknown,
    }
}

/// What this worker's runtime says of a container it was told to remove.
async fn state_after_removal(
    executor: &executor::BoxExecutor,
    task_id: &Uuid,
    container_id: &str,
) -> RuntimeState {
    if supports_inspect_status(executor) {
        resolve_reaped_state(true, runtime_state(executor, container_id).await, false)
    } else {
        let no_local = no_local_container(executor, task_id).await;
        resolve_reaped_state(false, RuntimeState::Unknown, no_local)
    }
}

pub(super) async fn runtime_stopped(executor: &executor::BoxExecutor, container_id: &str) -> bool {
    runtime_state(executor, container_id).await == RuntimeState::Stopped
}

/// How a cancelled execution's end is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Termination {
    /// Nothing shows it stopped: the reservation stays.
    Unconfirmed,
    /// Its runtime confirmed it stopped after the cancel.
    Confirmed,
    /// It ran to its end on its own before the cancel reached it.
    AlreadyEnded,
    /// Nothing shows it running, and its deadline is long past.
    PastDeadline,
}

/// How a cancelled container that started at `start` with `timeout_ms` is
/// known to have ended, from its runtime's `state` (`None` when no runtime
/// here knows the container).
fn termination(
    state: Option<RuntimeState>,
    start: DateTime<Utc>,
    timeout_ms: i64,
    now: DateTime<Utc>,
) -> Termination {
    let past_deadline =
        start + chrono::Duration::milliseconds(timeout_ms.max(0)) + UNCONFIRMED_RELEASE_GRACE < now;
    match state {
        Some(RuntimeState::Stopped) => Termination::Confirmed,
        Some(RuntimeState::Running) => Termination::Unconfirmed,
        Some(RuntimeState::Unknown) | None if past_deadline => Termination::PastDeadline,
        Some(RuntimeState::Unknown) | None => Termination::Unconfirmed,
    }
}

/// Settle a cancelled execution's quota. Missing measurements charge the
/// full reserved maximum, never zero.
pub(super) async fn settle(
    db: &DatabasePool,
    task_id: &Uuid,
    worker_id: &str,
    termination: Termination,
    measured: Option<(i64, i64)>,
) -> bool {
    settle_owned_by(db, task_id, Some(worker_id), termination, measured).await
}

/// [`settle`] for a row owned by `owner`, or by no worker when `None`: a row
/// that `Task::release_worker` let go before the cancel reached it.
pub(super) async fn settle_owned_by(
    db: &DatabasePool,
    task_id: &Uuid,
    owner: Option<&str>,
    termination: Termination,
    measured: Option<(i64, i64)>,
) -> bool {
    if termination == Termination::Unconfirmed {
        tracing::warn!(%task_id, "Cancelled execution termination is unconfirmed; retaining account quota reservation");
        return false;
    }
    let reservation =
        match tokio::time::timeout(DB_CALL_TIMEOUT, Task::quota_reservation(db, task_id)).await {
            Ok(Ok(reservation)) if reservation.duration_ms > 0 => reservation,
            _ => return false,
        };
    let (compute_units, duration_ms) =
        measured.unwrap_or((reservation.compute_units, reservation.duration_ms));
    if compute_units < 0 || duration_ms < 0 {
        return false;
    }
    let msg = match termination {
        Termination::Confirmed => "Task cancelled; its execution was stopped",
        Termination::AlreadyEnded => "Task cancelled after its execution had already ended",
        Termination::Unconfirmed | Termination::PastDeadline => {
            "Task cancelled; quota released after the deadline without termination evidence"
        }
    };
    let result = serde_json::json!({
        "$type": "::hot::task/Cancellation",
        "$val": {"msg": msg, "data": null},
        "compute-units": compute_units,
        "duration-ms": duration_ms,
        "quota-estimated": measured.is_none(),
        "termination-confirmed": matches!(
            termination,
            Termination::Confirmed | Termination::AlreadyEnded
        ),
    });
    let settled = match owner {
        Some(worker_id) => {
            tokio::time::timeout(
                DB_CALL_TIMEOUT,
                Task::complete(
                    db,
                    task_id,
                    &TaskStatus::Cancelled,
                    Some(&result),
                    Some(duration_ms),
                    Some(worker_id),
                ),
            )
            .await
        }
        None => {
            tokio::time::timeout(
                DB_CALL_TIMEOUT,
                Task::settle_ownerless_cancelled(db, task_id, &result, duration_ms),
            )
            .await
        }
    };
    match settled {
        Ok(Ok(settled)) => {
            if settled {
                box_room_changed(*task_id);
            }
            settled
        }
        Ok(Err(error)) => {
            tracing::warn!(%task_id, %error, "Failed to settle cancelled execution; quota reservation retained");
            false
        }
        Err(_) => {
            tracing::warn!(%task_id, "Timed out settling cancelled execution; quota reservation retained");
            false
        }
    }
}

/// [`settle_owned_by`] for a task whose worker is gone, so without a measured
/// duration, in the scope of the task's environment.
async fn settle_unattended(db: &DatabasePool, task: &Task, termination: Termination) -> bool {
    let Ok(Ok(env)) =
        tokio::time::timeout(DB_CALL_TIMEOUT, Env::get_env_uncached(db, &task.env_id)).await
    else {
        return false;
    };
    let exact = db.with_scope(DatabaseScope::Environment {
        org_id: env.org_id,
        env_id: task.env_id,
    });
    let owner = task.worker_id.as_deref();
    settle_owned_by(&exact, &task.task_id, owner, termination, None).await
}

/// Settle a cancelled task whose container an earlier worker left on this
/// worker's runtime, which was just told to remove it. Until the runtime
/// confirms that it is gone the quota stays reserved, and [`reap`] tries again.
pub(super) async fn settle_left_here(
    db: &DatabasePool,
    executor: &executor::BoxExecutor,
    task: &Task,
    container_id: &str,
) {
    remember_here(task.task_id, container_id);
    let state = state_after_removal(executor, &task.task_id, container_id).await;
    let termination = termination(
        Some(state),
        task.start_time.unwrap_or(task.created_at),
        task.timeout_ms,
        Utc::now(),
    );
    if settle_unattended(db, task, termination).await {
        SEEN_HERE.lock().remove(&task.task_id);
    }
}

/// Discover local containers before consulting a cancelled row. Absence on an
/// unrelated executor is not evidence that another host's process has stopped.
pub(super) async fn reap(
    db: &DatabasePool,
    executor: &executor::BoxExecutor,
    coordinator: &shutdown::TaskShutdownCoordinator,
    current_worker: &str,
) {
    let seen_before: Vec<Uuid> = SEEN_HERE.lock().keys().copied().collect();
    let candidates =
        match tokio::time::timeout(DB_CALL_TIMEOUT, Task::unsettled_cancelled_containers(db)).await
        {
            Ok(Ok(tasks)) => tasks,
            Ok(Err(error)) => {
                tracing::warn!(%error, "Cannot discover unsettled cancelled executions");
                return;
            }
            Err(_) => {
                tracing::warn!("Timed out discovering unsettled cancelled executions");
                return;
            }
        };
    // Those of tasks that were settled elsewhere.
    SEEN_HERE.lock().retain(|task_id, _| {
        !seen_before.contains(task_id) || candidates.iter().any(|task| task.task_id == *task_id)
    });
    if candidates.is_empty() {
        return;
    }
    let local = match local_containers(executor).await {
        Ok(containers) => containers,
        Err(error) => {
            tracing::warn!(%error, "Cannot establish local container ownership for cancellation recovery");
            return;
        }
    };
    for task in candidates {
        if coordinator.is_task_active(&task.task_id) {
            continue;
        }
        // `None` after `Task::release_worker`: no worker claims the row, so
        // only a local container or its deadline can settle it.
        let owner = task.worker_id.as_deref();
        if let Some(container_id) = local.get(&task.task_id) {
            remember_here(task.task_id, container_id);
        }
        let seen = SEEN_HERE.lock().get(&task.task_id).cloned();
        let container_id = seen.or_else(|| {
            // Only this exact worker generation may trust a saved runtime ID
            // that has already disappeared from its local container listing.
            (owner == Some(current_worker))
                .then(|| task.container_id.clone())
                .flatten()
        });
        let state = match container_id {
            Some(container_id) => {
                let gone = if supports_inspect_status(executor) {
                    runtime_stopped(executor, &container_id).await
                } else {
                    !local.contains_key(&task.task_id)
                };
                if gone {
                    Some(RuntimeState::Stopped)
                } else {
                    let _ = tokio::time::timeout(
                        CONTAINER_KILL_TIMEOUT,
                        executor.cleanup_orphan(&container_id, Some(&task.task_id.to_string())),
                    )
                    .await;
                    Some(state_after_removal(executor, &task.task_id, &container_id).await)
                }
            }
            // This generation ran the task, never recorded a container for
            // it, and has none labelled for it: setup failed before one
            // started, so nothing is running.
            None if owner == Some(current_worker) && task.container_id.is_none() => {
                Some(RuntimeState::Stopped)
            }
            // Another worker generation ran it: a lost host, or a restart.
            None => None,
        };
        let termination = termination(
            state,
            task.start_time.unwrap_or(task.created_at),
            task.timeout_ms,
            Utc::now(),
        );
        match termination {
            Termination::Unconfirmed if state.is_none() => {
                // The owning runtime may have settled it since this pass
                // listed it; then nothing needs recovery.
                if tokio::time::timeout(DB_CALL_TIMEOUT, Task::quota_reservation(db, &task.task_id))
                    .await
                    .is_ok_and(|res| res.is_ok_and(|reservation| reservation.duration_ms == 0))
                {
                    continue;
                }
                tracing::warn!(task_id=%task.task_id, worker_id=?owner, "Cancelled quota needs recovery on its owning runtime; no local ownership evidence");
                continue;
            }
            Termination::PastDeadline => {
                tracing::warn!(task_id=%task.task_id, worker_id=?owner, "Releasing a cancelled execution's quota after its deadline without termination evidence");
            }
            Termination::Unconfirmed | Termination::Confirmed | Termination::AlreadyEnded => {}
        }
        if settle_unattended(db, &task, termination).await {
            SEEN_HERE.lock().remove(&task.task_id);
            tracing::info!(task_id=%task.task_id, "Recovered cancelled execution; charged reserved maximum and released concurrency");
        }
    }
}

/// Whether this worker's runtime has no container labelled for `task_id`.
/// Every container a worker starts carries that label, so for the worker
/// generation that ran the task, absence means none was started or it is gone.
pub(super) async fn no_local_container(executor: &executor::BoxExecutor, task_id: &Uuid) -> bool {
    local_containers(executor)
        .await
        .is_ok_and(|local| !local.contains_key(task_id))
}

/// The containers of tasks on this worker's runtime, running or not, by task.
pub(super) async fn local_containers(
    executor: &executor::BoxExecutor,
) -> Result<HashMap<Uuid, String>, String> {
    match executor {
        executor::BoxExecutor::Docker(docker) => {
            use bollard::query_parameters::ListContainersOptionsBuilder;
            let options = ListContainersOptionsBuilder::default()
                .all(true)
                .filters(&HashMap::from([(
                    "label".to_owned(),
                    vec!["hot.dev/managed-by=hot-task-worker".to_owned()],
                )]))
                .build();
            let containers = tokio::time::timeout(
                DB_CALL_TIMEOUT,
                docker.docker.list_containers(Some(options)),
            )
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            Ok(containers
                .into_iter()
                .filter_map(|container| {
                    let task =
                        Uuid::parse_str(container.labels.as_ref()?.get("hot.dev/task-id")?).ok()?;
                    Some((task, container.id?))
                })
                .collect())
        }
        #[cfg(all(target_os = "linux", feature = "kata"))]
        executor::BoxExecutor::Kata(_) => {
            let containers =
                tokio::time::timeout(DB_CALL_TIMEOUT, executor.list_orphan_containers())
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
            Ok(containers
                .into_iter()
                .filter_map(|(id, task)| Some((Uuid::parse_str(task.as_deref()?).ok()?, id)))
                .collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn claimed_cancelled() -> (DatabasePool, Uuid) {
        let db = hot::db::test_db().await;
        let id = cancelled_box(&db, Uuid::now_v7()).await;
        (db, id)
    }

    /// A box of `env` that the worker `owner` ran when it was cancelled.
    async fn cancelled_box(db: &DatabasePool, env: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        Task::insert(
            db,
            &id,
            &env,
            &Uuid::now_v7(),
            &Uuid::now_v7(),
            None,
            "box",
            None,
            None,
            "container",
            60000,
            None,
        )
        .await
        .unwrap();
        assert!(Task::claim_for_worker(db, &id, "owner").await.unwrap());
        let DatabasePool::Sqlite(pool) = db else {
            unreachable!()
        };
        sqlx::query(
            "UPDATE task SET reserved_compute_units=60,reserved_duration_ms=60000 WHERE task_id=?",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
        assert!(Task::cancel(db, &id, &env).await.unwrap());
        id
    }

    /// The runtimes here listen on a Unix socket.
    #[cfg(unix)]
    mod left_by_an_earlier_worker {
        use super::*;

        /// The box a runtime has left from an earlier worker, and how the runtime
        /// behaves.
        #[derive(Default)]
        struct Runtime {
            /// The box's task, while the runtime lists the box.
            task: Option<Uuid>,
            /// The box's ID, if it isn't to stand for every box asked about.
            #[cfg(all(target_os = "linux", feature = "kata"))]
            id: Option<String>,
            /// The box no longer runs.
            stopped: bool,
            /// It can't stop the box.
            stuck: bool,
            /// It says nothing when asked to remove the box's task.
            #[cfg(all(target_os = "linux", feature = "kata"))]
            hangs: bool,
            /// The box's snapshot is removed (Kata).
            snapshot_removed: bool,
            /// It removes the box, and then says nothing about its containers.
            silent_once_removed: bool,
        }

        impl Runtime {
            fn silent(&self) -> bool {
                self.silent_once_removed && self.task.is_none()
            }

            /// Whether the box, which it can find only while it lists it,
            /// stopped.
            fn stop(&mut self) -> bool {
                self.stopped |= !self.stuck && self.task.is_some();
                self.stopped
            }
        }

        type SharedRuntime = std::sync::Arc<parking_lot::Mutex<Runtime>>;

        /// `SEEN_HERE` is of one worker, on one database.
        static ONE_WORKER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

        async fn docker_api(runtime: SharedRuntime, listener: tokio::net::UnixListener) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let answer = |request: &str| {
                let mut runtime = runtime.lock();
                let labels = |task| {
                    serde_json::json!({
                        "hot.dev/managed-by": "hot-task-worker",
                        "hot.dev/task-id": task,
                    })
                };
                let refused = (500, serde_json::json!({"message": "daemon is stuck"}));
                let done = (204, serde_json::Value::Null);
                let path = request.split([' ', '?']).nth(1).unwrap_or_default();
                if request.starts_with("GET") && runtime.silent() {
                    refused
                } else if path.ends_with("/containers/json") {
                    let boxes = runtime
                        .task
                        .map(|task| serde_json::json!({"Id": "left", "Labels": labels(task)}));
                    (200, serde_json::json!(Vec::from_iter(boxes)))
                } else if path.ends_with("/containers/left/json") {
                    match runtime.task {
                        Some(task) => {
                            let state = serde_json::json!({"Running": true});
                            let config = serde_json::json!({"Labels": labels(task)});
                            (200, serde_json::json!({"State": state, "Config": config}))
                        }
                        None => (404, serde_json::json!({"message": "No such container"})),
                    }
                } else if request.starts_with("DELETE") {
                    if runtime.stop() {
                        runtime.task = None;
                        done
                    } else {
                        refused
                    }
                } else if runtime.stuck {
                    refused
                } else {
                    done
                }
            };
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let (status, body) = answer(&String::from_utf8_lossy(&request[..read]));
                let body = if body.is_null() {
                    String::new()
                } else {
                    body.to_string()
                };
                let length = if status == 204 {
                    String::new()
                } else {
                    format!("Content-Length: {}\r\n", body.len())
                };
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\n{length}Connection: close\r\n\r\n{body}"
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        }

        /// A worker that finds the box of a cancelled task on its runtime gives
        /// the quota back once the runtime confirms that the box is gone: not
        /// while it can't be stopped, and not much later because the runtime was
        /// asked at a bad moment.
        async fn quota_waits_for_the_box(executor: executor::BoxExecutor, runtime: SharedRuntime) {
            let _one = ONE_WORKER.lock().await;
            let db = hot::db::test_db().await;
            let env = hot::db::insert_test_data(&db).await.unwrap().env_id;
            let publisher =
                hot::stream::StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false)
                    .unwrap();
            let queue = crate::tests::retry_test_queue("box-quota");
            let coordinator = shutdown::TaskShutdownCoordinator::new();
            let recover = async || match &executor {
                #[cfg(all(target_os = "linux", feature = "kata"))]
                executor::BoxExecutor::Kata(_) => {
                    crate::cleanup_kata_orphans(&executor, &db, &publisher, &queue).await;
                }
                executor::BoxExecutor::Docker(_) => {
                    crate::adopt_orphaned_containers(
                        &executor,
                        &db,
                        &publisher,
                        &queue,
                        &coordinator,
                        "next",
                    )
                    .await;
                }
            };
            // The database can't be read while the worker removes the box.
            let recover_blindly = async |task: Uuid| match &executor {
                #[cfg(all(target_os = "linux", feature = "kata"))]
                executor::BoxExecutor::Kata(_) => {
                    let blank = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
                    let blank = DatabasePool::Sqlite(blank);
                    crate::cleanup_kata_orphans(&executor, &blank, &publisher, &queue).await;
                }
                executor::BoxExecutor::Docker(_) => {
                    crate::abandon_deferred_adoption(&executor, task, "left").await;
                }
            };
            let again = || reap(&db, &executor, &coordinator, "next");
            let held = async |task: &Uuid| {
                let reserved = Task::quota_reservation(&db, task).await.unwrap();
                reserved.duration_ms > 0
            };

            let task = cancelled_box(&db, env).await;
            *runtime.lock() = Runtime {
                task: Some(task),
                ..Default::default()
            };
            recover().await;
            assert!(runtime.lock().stopped);
            assert!(!held(&task).await, "the box is gone");

            let task = cancelled_box(&db, env).await;
            *runtime.lock() = Runtime {
                task: Some(task),
                stuck: true,
                ..Default::default()
            };
            recover().await;
            assert!(held(&task).await, "the box still runs");
            again().await;
            assert!(held(&task).await, "the box still runs");
            assert!(!runtime.lock().snapshot_removed, "the box still runs");
            runtime.lock().stuck = false;
            again().await;
            assert!(runtime.lock().stopped);
            assert!(!held(&task).await, "the box is gone");
            let kata = !matches!(executor, executor::BoxExecutor::Docker(_));
            assert_eq!(runtime.lock().snapshot_removed, kata);

            let task = cancelled_box(&db, env).await;
            *runtime.lock() = Runtime {
                task: Some(task),
                silent_once_removed: true,
                ..Default::default()
            };
            recover().await;
            assert!(held(&task).await, "nothing says that the box is gone");
            again().await;
            assert!(held(&task).await, "nothing says that the box is gone");
            runtime.lock().silent_once_removed = false;
            again().await;
            assert!(!held(&task).await, "the runtime answers again");
            assert!(SEEN_HERE.lock().get(&task).is_none());

            let task = cancelled_box(&db, env).await;
            *runtime.lock() = Runtime {
                task: Some(task),
                ..Default::default()
            };
            recover_blindly(task).await;
            assert!(runtime.lock().stopped);
            assert!(held(&task).await, "the database didn't answer");
            again().await;
            assert!(!held(&task).await, "the box is gone");
        }

        /// The data volume of a box that can't be removed stays, as the box may
        /// still write to it.
        #[tokio::test]
        async fn a_stuck_box_keeps_its_data_volume() {
            let _one = ONE_WORKER.lock().await;
            let directory = SocketDirectory::new();
            let (socket, listener) = directory.listen();
            let runtime = SharedRuntime::default();
            let daemon = tokio::spawn(docker_api(runtime.clone(), listener));
            let executor = executor::BoxExecutor::docker_at(&socket).into();
            let db = hot::db::test_db().await;
            let env = hot::db::insert_test_data(&db).await.unwrap().env_id;
            let task = cancelled_box(&db, env).await;
            let db = db.into();
            let publisher =
                hot::stream::StreamPubSub::new(hot::stream::StreamPubSubType::Memory, None, false);
            let publisher = publisher.unwrap().into();
            let queue = crate::tests::retry_test_queue("box-volume").into();
            let coordinator = shutdown::TaskShutdownCoordinator::new().into();
            let volumes = directory.0.join("data");
            let volume = volumes.join(format!("{task}-1"));
            std::fs::create_dir_all(&volume).unwrap();
            let start = || {
                crate::recover_containers(
                    &executor,
                    &db,
                    &publisher,
                    &queue,
                    &coordinator,
                    "next",
                    &volumes,
                )
            };

            *runtime.lock() = Runtime {
                task: Some(task),
                stuck: true,
                ..Default::default()
            };
            start().await;
            assert!(volume.exists(), "the box still runs");
            runtime.lock().stuck = false;
            start().await;
            assert!(!volume.exists(), "the box is gone");
            daemon.abort();
        }

        /// A directory for a socket, whose path has to be short.
        struct SocketDirectory(std::path::PathBuf);

        impl SocketDirectory {
            fn new() -> Self {
                let name = Uuid::new_v4().simple().to_string();
                let directory =
                    std::path::Path::new("/tmp").join(format!("hot-quota-{}", &name[..8]));
                std::fs::create_dir_all(&directory).unwrap();
                Self(directory)
            }

            fn listen(&self) -> (std::path::PathBuf, tokio::net::UnixListener) {
                let socket = self.0.join("runtime.sock");
                let listener = tokio::net::UnixListener::bind(&socket).unwrap();
                (socket, listener)
            }
        }

        impl Drop for SocketDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[tokio::test]
        async fn docker_quota_waits_for_the_box() {
            let directory = SocketDirectory::new();
            let (socket, listener) = directory.listen();
            let runtime = SharedRuntime::default();
            let daemon = tokio::spawn(docker_api(runtime.clone(), listener));
            quota_waits_for_the_box(executor::BoxExecutor::docker_at(&socket), runtime).await;
            daemon.abort();
        }

        #[cfg(all(target_os = "linux", feature = "kata"))]
        async fn containerd_at(runtime: SharedRuntime, listener: tokio::net::UnixListener) {
            use tonic::codegen::tokio_stream::wrappers::UnixListenerStream;
            tonic::transport::Server::builder()
                .add_service(containerd::Containers(runtime.clone()))
                .add_service(containerd::Tasks(runtime.clone()))
                .add_service(containerd::Snapshots(runtime))
                .serve_with_incoming(UnixListenerStream::new(listener))
                .await
                .unwrap();
        }

        #[cfg(all(target_os = "linux", feature = "kata"))]
        #[tokio::test]
        async fn kata_quota_waits_for_the_box() {
            let directory = SocketDirectory::new();
            let (socket, listener) = directory.listen();
            let runtime = SharedRuntime::default();
            let daemon = tokio::spawn(containerd_at(runtime.clone(), listener));
            quota_waits_for_the_box(executor::BoxExecutor::kata_at(&socket).await, runtime).await;
            daemon.abort();
        }

        /// A box whose task isn't removed in time may still run, so it keeps
        /// its record and what it uses until a later cleanup.
        #[cfg(all(target_os = "linux", feature = "kata"))]
        #[tokio::test]
        async fn a_box_keeps_its_record_while_its_removal_hangs() {
            let directory = SocketDirectory::new();
            let (socket, listener) = directory.listen();
            let runtime = SharedRuntime::default();
            let daemon = tokio::spawn(containerd_at(runtime.clone(), listener));
            let executor = executor::BoxExecutor::kata_at(&socket).await;
            let task = Some(Uuid::now_v7());
            *runtime.lock() = Runtime {
                task,
                hangs: true,
                ..Default::default()
            };
            executor.cleanup_orphan("left", None).await;
            assert_eq!(runtime.lock().task, task);
            assert!(!runtime.lock().snapshot_removed);
            runtime.lock().hangs = false;
            executor.cleanup_orphan("left", None).await;
            assert_eq!(runtime.lock().task, None);
            assert!(runtime.lock().snapshot_removed);
            daemon.abort();
        }

        /// The attempts to set up a box share the network of the first, so it
        /// isn't given up while a later one may still run, though the first is
        /// long gone. A later cleanup finds it by the box's task.
        #[cfg(all(target_os = "linux", feature = "kata"))]
        #[tokio::test]
        async fn the_network_of_a_box_waits_for_every_attempt() {
            let directory = SocketDirectory::new();
            let (socket, listener) = directory.listen();
            let runtime = SharedRuntime::default();
            let daemon = tokio::spawn(containerd_at(runtime.clone(), listener));
            let executor = executor::BoxExecutor::kata_at(&socket).await;
            let task = Uuid::now_v7();
            let first = executor::container_id_for_trace(Some(&task.to_string()));
            let second = executor::retry_container_id(&first, 2);
            *runtime.lock() = Runtime {
                task: Some(task),
                id: Some(second.clone()),
                stuck: true,
                ..Default::default()
            };
            let teardowns = |id: &str| -> Vec<bool> {
                let teardowns = crate::cni::TEARDOWNS.lock();
                let of_id = teardowns.iter().filter(|(of, _)| of == id);
                of_id.map(|(_, stopped)| *stopped).collect()
            };
            let task = task.to_string();
            executor.cleanup_after_timeout(&task, true).await;
            assert_eq!(teardowns(&first), [false], "the second may still run");
            runtime.lock().stuck = false;
            executor.cleanup_orphan(&second, Some(&task)).await;
            assert_eq!(teardowns(&first), [false, true]);
            assert_eq!(runtime.lock().task, None);
            assert!(teardowns(&second).is_empty(), "it has no network");
            daemon.abort();
        }

        /// The container records, tasks and snapshots of a containerd.
        #[cfg(all(target_os = "linux", feature = "kata"))]
        mod containerd {
            use super::SharedRuntime;
            use bytes::{Buf, BufMut};
            use std::task::{Context, Poll};
            use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
            use tonic::codegen::{BoxFuture, Service, http};
            use tonic::{Request, Response, Status, body::Body};

            /// Leaves messages encoded.
            struct Encoded;

            impl Codec for Encoded {
                type Encode = Vec<u8>;
                type Decode = Vec<u8>;
                type Encoder = Self;
                type Decoder = Self;
                fn encoder(&mut self) -> Self {
                    Self
                }
                fn decoder(&mut self) -> Self {
                    Self
                }
            }

            impl Encoder for Encoded {
                type Item = Vec<u8>;
                type Error = Status;
                fn encode(
                    &mut self,
                    message: Vec<u8>,
                    to: &mut EncodeBuf<'_>,
                ) -> Result<(), Status> {
                    to.put_slice(&message);
                    Ok(())
                }
            }

            impl Decoder for Encoded {
                type Item = Vec<u8>;
                type Error = Status;
                fn decode(&mut self, from: &mut DecodeBuf<'_>) -> Result<Option<Vec<u8>>, Status> {
                    Ok(Some(from.copy_to_bytes(from.remaining()).to_vec()))
                }
            }

            /// A short field of a protobuf message.
            fn field(number: u8, value: &[u8]) -> Vec<u8> {
                let length = u8::try_from(value.len()).unwrap();
                assert!(length < 128);
                [&[number << 3 | 2, length], value].concat()
            }

            macro_rules! service {
                ($service:ident, $name:literal) => {
                    #[derive(Clone)]
                    pub(super) struct $service(pub(super) SharedRuntime);

                    impl tonic::server::NamedService for $service {
                        const NAME: &'static str = $name;
                    }

                    impl Service<http::Request<Body>> for $service {
                        type Response = http::Response<Body>;
                        type Error = std::convert::Infallible;
                        type Future = BoxFuture<Self::Response, Self::Error>;

                        fn poll_ready(
                            &mut self,
                            _: &mut Context<'_>,
                        ) -> Poll<Result<(), Self::Error>> {
                            Poll::Ready(Ok(()))
                        }

                        fn call(&mut self, request: http::Request<Body>) -> Self::Future {
                            let method = request.uri().path().rsplit_once("v1.");
                            let call = Call {
                                method: method.unwrap().1.to_owned(),
                                runtime: self.0.clone(),
                            };
                            Box::pin(async move {
                                Ok(tonic::server::Grpc::new(Encoded).unary(call, request).await)
                            })
                        }
                    }
                };
            }
            service!(Containers, "containerd.services.containers.v1.Containers");
            service!(Tasks, "containerd.services.tasks.v1.Tasks");
            service!(Snapshots, "containerd.services.snapshots.v1.Snapshots");

            struct Call {
                method: String,
                runtime: SharedRuntime,
            }

            impl tonic::server::UnaryService<Vec<u8>> for Call {
                type Response = Vec<u8>;
                type Future = BoxFuture<Response<Vec<u8>>, Status>;

                fn call(&mut self, request: Request<Vec<u8>>) -> Self::Future {
                    let mut runtime = self.runtime.lock();
                    // Requests about tasks and records begin with the box's ID.
                    let asked = |id: &String| {
                        let id = field(1, id.as_bytes());
                        request.get_ref().starts_with(&id)
                    };
                    let listed = runtime.task.is_some() && runtime.id.iter().all(asked);
                    let answer = match self.method.as_str() {
                        "Containers/List" if runtime.silent() => None,
                        "Containers/List" => Some(runtime.task.map_or_else(Vec::new, |task| {
                            let value = field(2, task.to_string().as_bytes());
                            let label = [field(1, b"hot.dev/task-id"), value].concat();
                            let id = runtime.id.as_deref().unwrap_or("left");
                            field(1, &[field(1, id.as_bytes()), field(2, &label)].concat())
                        })),
                        "Snapshots/Remove" => {
                            runtime.snapshot_removed = true;
                            Some(Vec::new())
                        }
                        "Tasks/Delete" if runtime.hangs => {
                            return Box::pin(std::future::pending());
                        }
                        _ if !listed => {
                            let missing = Status::not_found("no such container");
                            return Box::pin(std::future::ready(Err(missing)));
                        }
                        // It doesn't look whether the box still runs.
                        "Containers/Delete" => {
                            runtime.task = None;
                            Some(Vec::new())
                        }
                        "Tasks/Kill" | "Tasks/Delete" => runtime.stop().then(Vec::new),
                        method => unreachable!("{method}"),
                    };
                    let answer = answer
                        .map(Response::new)
                        .ok_or_else(|| Status::unavailable("containerd is stuck"));
                    Box::pin(std::future::ready(answer))
                }
            }
        }
    }

    #[test]
    fn only_runtime_exit_or_missing_container_confirms_termination() {
        assert_eq!(state(Ok(None)), RuntimeState::Running);
        assert_eq!(
            state(Err(executor::ExecutorError::Other(
                "daemon unavailable".into()
            ))),
            RuntimeState::Unknown
        );
        assert_eq!(state(Ok(Some(137))), RuntimeState::Stopped);
        assert_eq!(
            state(Err(executor::ExecutorError::ContainerNotFound(
                "known-local".into()
            ))),
            RuntimeState::Stopped
        );
    }

    #[test]
    fn an_unknown_container_is_released_only_long_after_its_deadline() {
        let start = Utc::now() - chrono::Duration::hours(1);
        let timeout_ms = 60_000;
        let within = start + chrono::Duration::minutes(10);
        let after = start + chrono::Duration::minutes(20);
        for state in [None, Some(RuntimeState::Unknown)] {
            assert_eq!(
                termination(state, start, timeout_ms, within),
                Termination::Unconfirmed
            );
            assert_eq!(
                termination(state, start, timeout_ms, after),
                Termination::PastDeadline
            );
        }
        // A runtime that says it runs keeps it, however late.
        assert_eq!(
            termination(Some(RuntimeState::Running), start, timeout_ms, after),
            Termination::Unconfirmed
        );
        assert_eq!(
            termination(Some(RuntimeState::Stopped), start, timeout_ms, within),
            Termination::Confirmed
        );
    }
    #[tokio::test]
    async fn termination_proof_and_owner_fence_control_cancellation_settlement() {
        let (db, id) = claimed_cancelled().await;
        assert!(
            !settle(
                &db,
                &id,
                "owner",
                Termination::Unconfirmed,
                Some((10, 10000))
            )
            .await
        );
        assert!(
            !settle(
                &db,
                &id,
                "stale-worker",
                Termination::Confirmed,
                Some((10, 10000))
            )
            .await
        );
        assert_eq!(
            Task::quota_reservation(&db, &id)
                .await
                .unwrap()
                .compute_units,
            60
        );
        assert!(settle(&db, &id, "owner", Termination::Confirmed, Some((10, 10000))).await);
        assert_eq!(
            Task::quota_reservation(&db, &id).await.unwrap().duration_ms,
            0
        );
        let task = Task::get(&db, &id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Cancelled.as_id());
        assert_eq!(task.result.unwrap()["compute-units"], 10);
        assert!(!settle(&db, &id, "owner", Termination::Confirmed, Some((0, 0))).await);
    }
    #[tokio::test]
    async fn confirmed_orphan_termination_charges_reserved_maximum() {
        let (db, id) = claimed_cancelled().await;
        assert!(settle(&db, &id, "owner", Termination::Confirmed, None).await);
        let task = Task::get(&db, &id).await.unwrap();
        let result = task.result.unwrap();
        assert_eq!(result["compute-units"], 60);
        assert_eq!(result["termination-confirmed"], true);
        assert_eq!(task.duration_ms, Some(60000));
    }

    #[tokio::test]
    async fn a_release_past_the_deadline_charges_reserved_maximum() {
        let (db, id) = claimed_cancelled().await;
        assert!(settle(&db, &id, "owner", Termination::PastDeadline, None).await);
        let task = Task::get(&db, &id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Cancelled.as_id());
        let result = task.result.unwrap();
        assert_eq!(result["compute-units"], 60);
        assert_eq!(result["quota-estimated"], true);
        assert_eq!(result["termination-confirmed"], false);
        assert_eq!(
            Task::quota_reservation(&db, &id).await.unwrap().duration_ms,
            0
        );
    }
    #[tokio::test]
    async fn a_released_then_cancelled_row_is_settled_without_an_owner() {
        // An owned row is out of the ownerless path's reach.
        let (db, owned) = claimed_cancelled().await;
        assert!(!settle_owned_by(&db, &owned, None, Termination::PastDeadline, None).await);

        // `release_worker` clears the owner of a running row; the cancel
        // that follows keeps the reservation.
        let (id, env) = (Uuid::now_v7(), Uuid::now_v7());
        Task::insert(
            &db,
            &id,
            &env,
            &Uuid::now_v7(),
            &Uuid::now_v7(),
            None,
            "box",
            None,
            None,
            "container",
            60000,
            None,
        )
        .await
        .unwrap();
        assert!(Task::claim_for_worker(&db, &id, "owner").await.unwrap());
        assert!(Task::release_worker(&db, &id, "owner").await.unwrap());
        assert!(Task::cancel(&db, &id, &env).await.unwrap());
        let listed = Task::unsettled_cancelled_containers(&db).await.unwrap();
        let row = listed.iter().find(|task| task.task_id == id).unwrap();
        assert_eq!(row.worker_id, None);
        let reserved = Task::quota_reservation(&db, &id).await.unwrap();
        assert!(reserved.duration_ms > 0);

        // No worker's fence matches it, and no evidence still means no release.
        assert!(!settle(&db, &id, "owner", Termination::PastDeadline, None).await);
        assert!(!settle_owned_by(&db, &id, None, Termination::Unconfirmed, None).await);
        assert!(settle_owned_by(&db, &id, None, Termination::PastDeadline, None).await);
        let task = Task::get(&db, &id).await.unwrap();
        assert_eq!(task.task_status_id, TaskStatus::Cancelled.as_id());
        assert_eq!(task.duration_ms, Some(reserved.duration_ms));
        let result = task.result.unwrap();
        assert_eq!(result["compute-units"], reserved.compute_units);
        assert_eq!(result["termination-confirmed"], false);
        assert_eq!(
            Task::quota_reservation(&db, &id).await.unwrap().duration_ms,
            0
        );
        assert!(!settle_owned_by(&db, &id, None, Termination::PastDeadline, None).await);
    }
    /// Run on a Docker host: cargo test -p hot_task_worker docker_cancellation_requires_exit_before_releasing_quota -- --ignored
    #[tokio::test]
    #[ignore = "requires local Docker and may pull alpine:3.21"]
    async fn docker_cancellation_requires_exit_before_releasing_quota() {
        let executor = executor::BoxExecutor::new(executor::Backend::Docker, 1, 5, None, None)
            .await
            .unwrap();
        let (db, id) = claimed_cancelled().await;
        let mut timings = executor::ContainerTimings::default();
        let container = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            executor.create_and_start(
                "alpine:3.21",
                Some(vec!["sleep".into(), "60".into()]),
                None,
                Some(&id.to_string()),
                None,
                None,
                tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                &mut timings,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!runtime_stopped(&executor, &container).await);
        assert!(
            !settle(
                &db,
                &id,
                "owner",
                if runtime_stopped(&executor, &container).await {
                    Termination::Confirmed
                } else {
                    Termination::Unconfirmed
                },
                None
            )
            .await
        );
        assert_eq!(
            Task::quota_reservation(&db, &id)
                .await
                .unwrap()
                .compute_units,
            60
        );
        tokio::time::timeout(CONTAINER_KILL_TIMEOUT, executor.kill_and_remove(&container))
            .await
            .unwrap();
        assert!(runtime_stopped(&executor, &container).await);
        assert!(
            settle(
                &db,
                &id,
                "owner",
                if runtime_stopped(&executor, &container).await {
                    Termination::Confirmed
                } else {
                    Termination::Unconfirmed
                },
                None
            )
            .await
        );
        assert_eq!(
            Task::quota_reservation(&db, &id).await.unwrap().duration_ms,
            0
        );
        assert_eq!(
            Task::get(&db, &id).await.unwrap().result.unwrap()["compute-units"],
            60
        );
    }

    #[test]
    fn reaped_state_uses_no_local_container_when_inspect_is_unsupported() {
        // Kata does not support inspect_status; confirming no local container
        // remains after cleanup_orphan proves termination.
        assert_eq!(
            resolve_reaped_state(false, RuntimeState::Unknown, true),
            RuntimeState::Stopped
        );
        assert_eq!(
            resolve_reaped_state(false, RuntimeState::Unknown, false),
            RuntimeState::Unknown
        );
        // Backends that support inspect_status trust its result directly.
        assert_eq!(
            resolve_reaped_state(true, RuntimeState::Running, true),
            RuntimeState::Running
        );
        assert_eq!(
            resolve_reaped_state(true, RuntimeState::Stopped, false),
            RuntimeState::Stopped
        );
    }
}
