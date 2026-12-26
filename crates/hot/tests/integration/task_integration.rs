//! Integration tests for the Hot Task system.
//!
//! Tests the full lifecycle: DB insert -> queue -> worker processes -> DB complete,
//! as well as send/receive via StreamPubSub and TaskMessage events.

use hot::data::serialization::Serialization;
use hot::db::{self, DatabasePool, Task, TaskStatus};
use hot::lang::hot::task::TaskRequest;
use hot::queue::{ProcessingQueue, Queue, QueueProcessor, QueueType};
use hot::stream::{
    StreamEvent, StreamNext, StreamPubSub, StreamPubSubType, StreamPublisher,
    StreamSubscriberFactory,
};
use hot::val;
use std::sync::Arc;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

async fn create_test_db() -> DatabasePool {
    let db_conf = val!({
        "uri": "sqlite::memory:",
        "schema": "hot"
    });

    let db = db::create_db_pool(&db_conf).await.unwrap();

    match &db {
        DatabasePool::Sqlite(pool) => {
            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            // crates/hot/ -> crates/ -> workspace root
            let migration_path = manifest_dir
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("resources/db/sqlite/migrations");

            let migrator = sqlx::migrate::Migrator::new(migration_path)
                .await
                .expect("Failed to create migrator");
            migrator.run(pool).await.expect("Failed to run migrations");
        }
        _ => panic!("Expected SQLite database for tests"),
    }

    db
}

async fn create_test_db_with_data() -> (DatabasePool, db::TestData) {
    let db = create_test_db().await;
    let test_data = db::insert_test_data(&db).await.unwrap();
    (db, test_data)
}

fn make_task_request(test_data: &db::TestData) -> (Uuid, TaskRequest) {
    let task_id = Uuid::now_v7();
    let request = TaskRequest {
        task_id: task_id.to_string(),
        function_name: "::myapp/background-job".to_string(),
        args: serde_json::json!({"input": "test-data"}),
        stream_id: test_data.stream_id.to_string(),
        env_id: test_data.env_id.to_string(),
        build_id: test_data.build_id.to_string(),
        org_id: Some(test_data.org_id.to_string()),
        user_id: Some(test_data.user_id.to_string()),
        project_id: None,
        project_name: Some("test-project".to_string()),
        timeout_ms: 60_000,
        task_type: "code".to_string(),
        created_at_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
        origin_run_id: None,
    };
    (task_id, request)
}

// ---------------------------------------------------------------------------
// Task DB lifecycle
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_task_full_db_lifecycle() {
    let (db, td) = create_test_db_with_data().await;
    let (task_id, _) = make_task_request(&td);

    // Insert
    Task::insert(
        &db,
        &task_id,
        &td.env_id,
        &td.stream_id,
        &td.build_id,
        Some(&td.run_id),
        "::app/worker",
        Some(&serde_json::json!({"x": 1})),
        None,
        "code",
        300_000,
        Some(&td.user_id),
    )
    .await
    .unwrap();

    let task = Task::get(&db, &task_id).await.unwrap();
    assert_eq!(task.task_status_id, TaskStatus::Queued.as_id());

    // Mark running
    Task::mark_running(&db, &task_id).await.unwrap();
    let task = Task::get(&db, &task_id).await.unwrap();
    assert_eq!(task.task_status_id, TaskStatus::Running.as_id());

    // Complete
    let result = serde_json::json!({"output": "done"});
    Task::complete(
        &db,
        &task_id,
        &TaskStatus::Completed,
        Some(&result),
        None,
        None,
    )
    .await
    .unwrap();
    let task = Task::get(&db, &task_id).await.unwrap();
    assert_eq!(task.task_status_id, TaskStatus::Completed.as_id());
    assert!(task.duration_ms.is_some());
    assert!(task.stop_time.is_some());
}

#[tokio::test]
async fn test_task_failure_lifecycle() {
    let (db, td) = create_test_db_with_data().await;
    let (task_id, _) = make_task_request(&td);

    Task::insert(
        &db,
        &task_id,
        &td.env_id,
        &td.stream_id,
        &td.build_id,
        Some(&td.run_id),
        "::app/failing",
        None,
        None,
        "code",
        60_000,
        None,
    )
    .await
    .unwrap();

    Task::mark_running(&db, &task_id).await.unwrap();

    let err = serde_json::json!({"error": "something broke"});
    Task::complete(&db, &task_id, &TaskStatus::Failed, Some(&err), None, None)
        .await
        .unwrap();

    let task = Task::get(&db, &task_id).await.unwrap();
    assert_eq!(task.task_status_id, TaskStatus::Failed.as_id());
}

#[tokio::test]
async fn test_task_timeout_lifecycle() {
    let (db, td) = create_test_db_with_data().await;
    let (task_id, _) = make_task_request(&td);

    Task::insert(
        &db,
        &task_id,
        &td.env_id,
        &td.stream_id,
        &td.build_id,
        Some(&td.run_id),
        "::app/slow",
        None,
        None,
        "code",
        1000,
        None,
    )
    .await
    .unwrap();

    Task::mark_running(&db, &task_id).await.unwrap();

    let err = serde_json::json!({"error": "Task timed out"});
    Task::complete(&db, &task_id, &TaskStatus::TimedOut, Some(&err), None, None)
        .await
        .unwrap();

    let task = Task::get(&db, &task_id).await.unwrap();
    assert_eq!(task.task_status_id, TaskStatus::TimedOut.as_id());
}

// ---------------------------------------------------------------------------
// TaskRequest queue round-trip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_task_request_queue_enqueue_dequeue() {
    let queue = ProcessingQueue::<TaskRequest>::new_with_cluster(
        QueueType::Memory,
        "test:task".to_string(),
        None,
        false,
        Serialization::Json,
    )
    .unwrap();

    let task_id = Uuid::now_v7();
    let request = TaskRequest {
        task_id: task_id.to_string(),
        function_name: "::ns/handler".to_string(),
        args: serde_json::json!({"key": "value"}),
        stream_id: Uuid::now_v7().to_string(),
        env_id: Uuid::now_v7().to_string(),
        build_id: Uuid::now_v7().to_string(),
        org_id: None,
        user_id: None,
        project_id: None,
        project_name: None,
        timeout_ms: 300_000,
        task_type: "code".to_string(),
        created_at_unix_ms: 1700000000000,
        origin_run_id: None,
    };

    queue.enqueue(request.clone()).await.unwrap();

    let dequeued = queue
        .dequeue_and_work(|msg: TaskRequest| async move {
            assert_eq!(msg.task_id, task_id.to_string());
            assert_eq!(msg.function_name, "::ns/handler");
            assert_eq!(msg.args["key"], "value");
            assert_eq!(msg.timeout_ms, 300_000);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(msg)
        })
        .await
        .unwrap();

    assert!(dequeued.is_some());
    let msg = dequeued.unwrap();
    assert_eq!(msg.task_type, "code");
}

#[tokio::test]
async fn test_task_queue_empty_returns_none() {
    let queue = ProcessingQueue::<TaskRequest>::new_with_cluster(
        QueueType::Memory,
        "test:task:empty".to_string(),
        None,
        false,
        Serialization::Json,
    )
    .unwrap();

    let result = queue
        .dequeue_and_work(|_msg: TaskRequest| async {
            panic!("Should not be called");
            #[allow(unreachable_code)]
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await
        .unwrap();

    assert!(result.is_none());
}

// ---------------------------------------------------------------------------
// Task and schedule IDs only name rows in the caller's environment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_task_lookups_are_scoped_to_the_callers_env() {
    let (db, td) = create_test_db_with_data().await;
    let (task_id, _) = make_task_request(&td);
    Task::insert(
        &db,
        &task_id,
        &td.env_id,
        &td.stream_id,
        &td.build_id,
        Some(&td.run_id),
        "::app/worker",
        None,
        None,
        "code",
        300_000,
        Some(&td.user_id),
    )
    .await
    .unwrap();
    Task::set_checkpoint(&db, &task_id, &serde_json::json!({"step": 3}))
        .await
        .unwrap();

    // SQLite has no RLS, so another environment must be refused by the query.
    let other_env = Uuid::now_v7();
    assert!(matches!(
        Task::get_in_env(&db, &task_id, &other_env).await,
        Err(db::TaskError::NotFound)
    ));
    assert!(matches!(
        Task::get_checkpoint(&db, &task_id, &other_env).await,
        Err(db::TaskError::NotFound)
    ));
    assert!(!Task::cancel(&db, &task_id, &other_env).await.unwrap());
    assert_eq!(
        Task::get(&db, &task_id).await.unwrap().status(),
        Some(TaskStatus::Queued)
    );

    assert_eq!(
        Task::get_in_env(&db, &task_id, &td.env_id)
            .await
            .unwrap()
            .task_id,
        task_id
    );
    assert_eq!(
        Task::get_checkpoint(&db, &task_id, &td.env_id)
            .await
            .unwrap(),
        Some(serde_json::json!({"step": 3}))
    );
    assert!(Task::cancel(&db, &task_id, &td.env_id).await.unwrap());
}

#[tokio::test]
async fn test_schedule_cancel_is_scoped_to_the_callers_env() {
    use hot::db::schedule::{Schedule, SchedulePolicy, ScheduleType};

    let (db, td) = create_test_db_with_data().await;
    let schedule_id = Uuid::now_v7();
    Schedule::insert_dynamic_schedule(
        &db,
        &schedule_id,
        &td.build_id,
        &ScheduleType::Cron("0 * * * *".to_string()),
        SchedulePolicy::self_hosted_default(),
        "::app",
        "hourly",
        None,
        None,
    )
    .await
    .unwrap();

    let other_env = Uuid::now_v7();
    assert!(
        !Schedule::cancel_schedule_in_env(&db, &schedule_id, &other_env)
            .await
            .unwrap()
    );
    assert!(
        Schedule::cancel_schedule_in_env(&db, &schedule_id, &td.env_id)
            .await
            .unwrap()
    );
}

// ---------------------------------------------------------------------------
// StreamEvent::TaskMessage pub/sub round-trip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_task_message_pubsub_round_trip() {
    let pubsub = Arc::new(StreamPubSub::new(StreamPubSubType::Memory, None, false).unwrap());

    let task_id = Uuid::now_v7();

    // Subscribe before publishing
    let mut sub = pubsub.subscribe(task_id).await.unwrap();

    // Publish a TaskMessage
    let event = StreamEvent::TaskMessage {
        task_id: task_id.to_string(),
        env_id: None,
        payload: serde_json::json!({"command": "process", "data": [1, 2, 3]}),
    };
    pubsub.publish(event).await.unwrap();

    // Receive from subscription
    let received = tokio::time::timeout(std::time::Duration::from_secs(2), sub.next())
        .await
        .expect("Timed out waiting for message");

    match received {
        StreamNext::Event(StreamEvent::TaskMessage {
            task_id: tid,
            payload,
            ..
        }) => {
            assert_eq!(tid, task_id.to_string());
            assert_eq!(payload["command"], "process");
            assert_eq!(payload["data"], serde_json::json!([1, 2, 3]));
        }
        other => panic!("Expected TaskMessage, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_task_message_multiple_messages() {
    let pubsub = Arc::new(StreamPubSub::new(StreamPubSubType::Memory, None, false).unwrap());

    let task_id = Uuid::now_v7();
    let mut sub = pubsub.subscribe(task_id).await.unwrap();

    for i in 0..3 {
        let event = StreamEvent::TaskMessage {
            task_id: task_id.to_string(),
            env_id: None,
            payload: serde_json::json!({"seq": i}),
        };
        pubsub.publish(event).await.unwrap();
    }

    for i in 0..3 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(2), sub.next())
            .await
            .expect("Timed out");

        match msg {
            StreamNext::Event(StreamEvent::TaskMessage { payload, .. }) => {
                assert_eq!(payload["seq"], i);
            }
            other => panic!("Expected TaskMessage seq={}, got: {:?}", i, other),
        }
    }
}

// ---------------------------------------------------------------------------
// DB queries: get_by_stream, get_by_env
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_get_tasks_by_stream() {
    let (db, td) = create_test_db_with_data().await;

    for i in 0..3 {
        let task_id = Uuid::now_v7();
        Task::insert(
            &db,
            &task_id,
            &td.env_id,
            &td.stream_id,
            &td.build_id,
            Some(&td.run_id),
            &format!("::app/task-{}", i),
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();
    }

    let tasks = Task::get_by_stream(&db, &td.stream_id, &td.env_id, Some(10))
        .await
        .unwrap();
    assert_eq!(tasks.len(), 3);
}

#[tokio::test]
async fn test_get_tasks_by_env() {
    let (db, td) = create_test_db_with_data().await;

    for i in 0..2 {
        let task_id = Uuid::now_v7();
        Task::insert(
            &db,
            &task_id,
            &td.env_id,
            &td.stream_id,
            &td.build_id,
            Some(&td.run_id),
            &format!("::app/env-task-{}", i),
            None,
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();
    }

    let tasks = Task::get_by_env(&db, &td.env_id, Some(10), None)
        .await
        .unwrap();
    assert_eq!(tasks.len(), 2);
}

/// Lists and counts filtered by status name keep the tasks a scan by name
/// would, newest first, whatever the statuses, other filters and page.
pub(crate) async fn check_task_status_filters(db: &DatabasePool, td: &db::TestData) {
    const NAMES: [&str; 6] = [
        "queued",
        "running",
        "completed",
        "failed",
        "cancelled",
        "timed_out",
    ];
    // The filters use the IDs in the code, so they must be the database's.
    let stored: Vec<(i16, String)> = match db {
        DatabasePool::Postgres(pool) => {
            sqlx::query_as("SELECT task_status_id, name FROM hot.task_status")
                .fetch_all(pool)
                .await
        }
        DatabasePool::Sqlite(pool) => {
            sqlx::query_as("SELECT task_status_id, name FROM task_status")
                .fetch_all(pool)
                .await
        }
    }
    .unwrap();
    assert_eq!(stored.len(), NAMES.len());
    for (id, name) in stored {
        assert_eq!(name.parse::<TaskStatus>().unwrap().as_id(), id);
    }

    // No task times out, and one status holds most of them.
    let statuses = [
        "completed",
        "completed",
        "failed",
        "completed",
        "queued",
        "completed",
        "cancelled",
        "completed",
        "running",
        "failed",
        "completed",
        "completed",
        "cancelled",
        "completed",
    ];
    let mut tasks = Vec::new();
    for (i, status) in statuses.into_iter().enumerate() {
        let id = Uuid::now_v7();
        Task::insert(
            db,
            &id,
            &td.env_id,
            &td.stream_id,
            &td.build_id,
            Some(&td.run_id),
            if i % 3 == 0 {
                "::demo/resize"
            } else {
                "::demo/send"
            },
            Some(&serde_json::json!({"n": i})),
            None,
            if i % 2 == 0 { "code" } else { "container" },
            60_000,
            None,
        )
        .await
        .unwrap();
        if status == "cancelled" {
            assert!(Task::cancel(db, &id, &td.env_id).await.unwrap());
        } else if status != "queued" {
            assert!(Task::mark_running(db, &id).await.unwrap());
        }
        if matches!(status, "completed" | "failed") {
            let status = status.parse().unwrap();
            assert!(
                Task::complete(db, &id, &status, None, None, None)
                    .await
                    .unwrap()
            );
        }
        let task = Task::get(db, &id).await.unwrap();
        assert_eq!(task.status, status);
        tasks.push(task);
        // SQLite compares creation times to the millisecond.
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
    tasks.sort_by_key(|task| std::cmp::Reverse(task.created_at));

    let cutoff = tasks[8].created_at;
    let task_id = tasks[5].task_id.to_string();
    for mask in 0..1 << 7 {
        // The seventh name is no status.
        let names: Vec<&str> = NAMES
            .into_iter()
            .chain(["bogus"])
            .enumerate()
            .filter_map(|(bit, name)| (mask & (1 << bit) != 0).then_some(name))
            .collect();
        for (types, since, search) in [
            (None, None, None),
            (Some(&["container"][..]), None, None),
            (Some(&["bogus", "code"][..]), Some(cutoff), Some("resize")),
            (None, Some(cutoff), None),
            (None, None, Some(task_id.as_str())),
        ] {
            let kept: Vec<Uuid> = tasks
                .iter()
                .filter(|task| names.is_empty() || names.contains(&task.status.as_str()))
                .filter(|task| types.is_none_or(|t| t.contains(&task.task_type.as_str())))
                .filter(|task| since.is_none_or(|since| task.created_at >= since))
                .filter(|task| match search {
                    Some("resize") => task.function_name == "::demo/resize",
                    Some(id) => task.task_id.to_string() == id,
                    None => true,
                })
                .map(|task| task.task_id)
                .collect();
            let case = format!("{names:?} {types:?} {since:?} {search:?}");
            let count =
                Task::get_filtered_count_by_env(db, &td.env_id, Some(&names), types, since, search)
                    .await
                    .unwrap();
            assert_eq!(count, kept.len() as i64, "{case}");
            for (limit, offset) in [(100, 0), (3, 0), (3, 2), (5, 100), (3, i64::MAX)] {
                let page = Task::get_filtered_by_env(
                    db,
                    &td.env_id,
                    Some(&names),
                    types,
                    since,
                    search,
                    limit,
                    offset,
                )
                .await
                .unwrap();
                let listed: Vec<Uuid> = page.iter().map(|task| task.task_id).collect();
                let expected: Vec<Uuid> = kept
                    .iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                    .copied()
                    .collect();
                assert_eq!(listed, expected, "{case} limit {limit} offset {offset}");
                for task in page {
                    let stored = tasks.iter().find(|t| t.task_id == task.task_id).unwrap();
                    assert_eq!(task.status, stored.status, "{case}");
                    assert_eq!(task.args, stored.args, "{case}");
                    assert_eq!(task.origin_run_fn, stored.origin_run_fn, "{case}");
                }
            }
        }
    }
}

/// A poll of a task that has not finished answers None, and the first one after
/// it finishes answers with the whole row.
pub(crate) async fn check_get_finished_in_env(db: &DatabasePool, td: &db::TestData) {
    let missing = Task::get_finished_in_env(db, &Uuid::now_v7(), &td.env_id).await;
    assert!(matches!(missing, Err(db::TaskError::NotFound)));
    for status in ["completed", "failed", "timed_out", "cancelled"] {
        let id = Uuid::now_v7();
        Task::insert(
            db,
            &id,
            &td.env_id,
            &td.stream_id,
            &td.build_id,
            Some(&td.run_id),
            "::demo/work",
            Some(&serde_json::json!([1, "two"])),
            None,
            "code",
            60_000,
            None,
        )
        .await
        .unwrap();
        let poll = async || Task::get_finished_in_env(db, &id, &td.env_id).await;
        assert!(poll().await.unwrap().is_none(), "queued");
        assert!(Task::mark_running(db, &id).await.unwrap());
        assert!(poll().await.unwrap().is_none(), "running");
        if status == "cancelled" {
            assert!(Task::cancel(db, &id, &td.env_id).await.unwrap());
        } else {
            let result = serde_json::json!({"text": "done"});
            let status = status.parse().unwrap();
            assert!(
                Task::complete(db, &id, &status, Some(&result), None, None)
                    .await
                    .unwrap()
            );
        }
        let finished = poll().await.unwrap().expect("the task has finished");
        assert_eq!(finished.status, status);
        assert_eq!(
            format!("{finished:?}"),
            format!("{:?}", Task::get_in_env(db, &id, &td.env_id).await.unwrap())
        );
        // Another environment's task is not there, finished or not.
        let elsewhere = Task::get_finished_in_env(db, &id, &Uuid::now_v7()).await;
        assert!(matches!(elsewhere, Err(db::TaskError::NotFound)));
    }
}

#[tokio::test]
async fn task_filters_by_status_name_keep_the_matching_tasks() {
    let (db, td) = create_test_db_with_data().await;
    check_task_status_filters(&db, &td).await;
}

#[tokio::test]
async fn an_unfinished_task_is_polled_without_its_row() {
    let (db, td) = create_test_db_with_data().await;
    check_get_finished_in_env(&db, &td).await;
}

// ---------------------------------------------------------------------------
// TaskRequest serialization integrity across queue boundaries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_task_request_preserves_all_fields_through_queue() {
    let queue = ProcessingQueue::<TaskRequest>::new_with_cluster(
        QueueType::Memory,
        "test:task:fields".to_string(),
        None,
        false,
        Serialization::Json,
    )
    .unwrap();

    let original = TaskRequest {
        task_id: "019506ab-1234-7000-8000-aaaaaaaaaaaa".to_string(),
        function_name: "::myapp::workers/heavy-compute".to_string(),
        args: serde_json::json!({
            "nested": {"deep": true},
            "array": [1, 2, 3],
            "null_field": null
        }),
        stream_id: "019506ab-1234-7000-8000-bbbbbbbbbbbb".to_string(),
        env_id: "019506ab-1234-7000-8000-cccccccccccc".to_string(),
        build_id: "019506ab-1234-7000-8000-dddddddddddd".to_string(),
        org_id: Some("019506ab-1234-7000-8000-eeeeeeeeeeee".to_string()),
        user_id: Some("019506ab-1234-7000-8000-ffffffffffff".to_string()),
        project_id: Some("019506ab-5678-7000-8000-111111111111".to_string()),
        project_name: Some("my-project".to_string()),
        timeout_ms: 3_600_000,
        task_type: "container".to_string(),
        created_at_unix_ms: 1700000000000,
        origin_run_id: None,
    };

    queue.enqueue(original.clone()).await.unwrap();

    let result = queue
        .dequeue_and_work(|msg: TaskRequest| async move {
            assert_eq!(msg.task_id, "019506ab-1234-7000-8000-aaaaaaaaaaaa");
            assert_eq!(msg.function_name, "::myapp::workers/heavy-compute");
            assert_eq!(msg.args["nested"]["deep"], true);
            assert_eq!(msg.args["array"], serde_json::json!([1, 2, 3]));
            assert!(msg.args["null_field"].is_null());
            assert_eq!(msg.stream_id, "019506ab-1234-7000-8000-bbbbbbbbbbbb");
            assert_eq!(
                msg.org_id,
                Some("019506ab-1234-7000-8000-eeeeeeeeeeee".to_string())
            );
            assert_eq!(
                msg.user_id,
                Some("019506ab-1234-7000-8000-ffffffffffff".to_string())
            );
            assert_eq!(
                msg.project_id,
                Some("019506ab-5678-7000-8000-111111111111".to_string())
            );
            assert_eq!(msg.project_name, Some("my-project".to_string()));
            assert_eq!(msg.timeout_ms, 3_600_000);
            assert_eq!(msg.task_type, "container");
            assert_eq!(msg.created_at_unix_ms, 1700000000000);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await
        .unwrap();

    assert!(result.is_some());
}
