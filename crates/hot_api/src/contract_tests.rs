//! What `/v1` promises its callers, checked through the router `hot api` serves:
//! request IDs, partial updates, refused input, idempotent creates and error
//! codes.

use crate::server::build_router;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use futures::StreamExt;
use hot::db::api_key::ApiKey;
use hot::db::build::Build;
use hot::db::project::Project;
use hot::db::run::{Run, RunType};
use hot::db::{DatabasePool, TestData};
use hot::stream::{EnvSubscriberFactory, StreamSubscriberFactory};
use serde_json::{Value, json};
use sha2::Digest;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

struct Api {
    app: Router,
    db: Arc<DatabasePool>,
    data: TestData,
    token: String,
    pubsub: Arc<hot::stream::StreamPubSub>,
    _storage: tempfile::TempDir,
}

async fn api() -> Api {
    static KEY: std::sync::Once = std::sync::Once::new();
    // SAFETY: once, to the value every test in this binary sets.
    KEY.call_once(|| unsafe {
        std::env::set_var(
            "HOT_ENCRYPTION_KEY",
            "0000000000000000000000000000000000000000000000000000000000000000",
        );
    });
    let db = Arc::new(hot::db::test_db().await);
    let data = hot::db::insert_test_data(&db).await.unwrap();
    let key_id = Uuid::now_v7();
    let (token, hash) = ApiKey::generate_api_key(&key_id).unwrap();
    ApiKey::insert_api_key(
        &db,
        &key_id,
        &data.env_id,
        "contract",
        &serde_json::from_str(&hash).unwrap(),
        &data.user_id,
        &json!({"*:*": ["*"]}),
    )
    .await
    .unwrap();
    let storage = tempfile::tempdir().unwrap();
    let conf = hot::val!({"queue": {"type": "memory"}, "serialization": {"type": "json"}});
    let kind = hot::stream::StreamPubSubType::Memory;
    let pubsub = Arc::new(hot::stream::StreamPubSub::new(kind, None, false).unwrap());
    let state: crate::ApiStateData = (
        db.clone(),
        Arc::new(Box::new(hot::storage::LocalBuildStorage::new(
            storage.path().join("builds"),
        ))),
        Arc::new(conf.clone()),
        Some(pubsub.clone()),
    );
    let app = build_router(
        state,
        Arc::new(Box::new(hot::file_storage::LocalFileStorage::new(
            storage.path().join("files"),
        ))),
        None,
        Arc::new(crate::client_ip::ClientIpPolicy::from_conf(&conf).unwrap()),
        10 * 1024 * 1024,
        16,
    )
    .layer(axum::Extension(axum::extract::ConnectInfo(
        std::net::SocketAddr::from(([127, 0, 0, 1], 40000)),
    )));
    Api {
        app,
        db,
        data,
        token,
        pubsub,
        _storage: storage,
    }
}

impl Api {
    fn request(&self, method: &str, path: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {}", self.token))
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (parts.status, parts.headers, body)
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let request = self
            .request(method, path)
            .header("content-type", "application/json")
            .header("content-length", body.len())
            .body(Body::from(body))
            .unwrap();
        let (status, _, body) = self.send(request).await;
        (status, body)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.call("GET", path, Value::Null).await
    }

    async fn upload(&self, build_id: Uuid, hash: &str, file: &[u8]) -> (StatusCode, Value) {
        let mut body = format!(
            "--b\r\nContent-Disposition: form-data; name=\"hash\"\r\n\r\n{hash}\r\n\
             --b\r\nContent-Disposition: form-data; name=\"build_id\"\r\n\r\n{build_id}\r\n\
             --b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"b.zip\"\r\n\
             Content-Type: application/zip\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(file);
        body.extend_from_slice(b"\r\n--b--\r\n");
        let request = self
            .request(
                "POST",
                &format!("/v1/projects/{}/builds", self.data.project_id),
            )
            .header("content-type", "multipart/form-data; boundary=b")
            .body(Body::from(body))
            .unwrap();
        let (status, _, body) = self.send(request).await;
        (status, body)
    }

    /// Subscribe, and return the `event:published` payload that opens the stream.
    async fn subscribe_with(&self, body: Value) -> Result<Value, (StatusCode, Value)> {
        let request = self
            .request("POST", "/v1/streams/subscribe-with-event")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        if status != StatusCode::OK {
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            return Err((status, serde_json::from_slice(&bytes).unwrap()));
        }
        let first = response
            .into_body()
            .into_data_stream()
            .next()
            .await
            .unwrap()
            .unwrap();
        let first = String::from_utf8(first.to_vec()).unwrap();
        let data = first
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap_or_else(|| panic!("no data in {first}"));
        Ok(serde_json::from_str(data).unwrap())
    }
}

pub(crate) fn bundle(manifest: &str) -> Vec<u8> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file("manifest.hot", zip::write::FileOptions::<()>::default())
        .unwrap();
    zip.write_all(manifest.as_bytes()).unwrap();
    zip.finish().unwrap().into_inner()
}

#[tokio::test]
async fn the_body_names_the_same_request_as_the_header() {
    let api = api().await;
    for (path, field) in [
        ("/v1/projects", "meta"),
        ("/v1/service-keys", "meta"),
        ("/v1/sessions", "meta"),
        ("/v1/runs/00000000-0000-0000-0000-000000000001", "error"),
        ("/v1/no-such-route", "error"),
    ] {
        for sent in [None, Some("lb-42.a")] {
            let mut request = api.request("GET", path);
            if let Some(id) = sent {
                request = request.header("x-request-id", id);
            }
            let (_, headers, body) = api.send(request.body(Body::empty()).unwrap()).await;
            let header = headers["x-request-id"].to_str().unwrap();
            assert_eq!(body[field]["request_id"], header, "{path}: {body}");
            if let Some(id) = sent {
                assert_eq!(header, id);
            }
        }
    }
}

#[tokio::test]
async fn a_service_key_patch_changes_only_what_it_names() {
    let api = api().await;
    let (status, body) = api
        .call(
            "POST",
            "/v1/service-keys",
            json!({"name": "k", "permissions": {"event:*": ["create"]}, "metadata": {"customer": "acme"}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let path = format!(
        "/v1/service-keys/{}",
        body["data"]["service_key_id"].as_str().unwrap()
    );
    let kept = json!({"customer": "acme"});

    let (status, body) = api.call("PATCH", &path, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["metadata"], kept);

    for wrong in [json!({"metdata": {"plan": "pro"}}), json!({"name": "new"})] {
        let (status, body) = api.call("PATCH", &path, wrong).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown field"),
            "{body}"
        );
    }
    assert_eq!(api.get(&path).await.1["data"]["metadata"], kept);

    let (_, body) = api
        .call("PATCH", &path, json!({"metadata": {"plan": "pro"}}))
        .await;
    assert_eq!(body["data"]["metadata"], json!({"plan": "pro"}));
    let (status, _) = api.call("PATCH", &path, json!({"metadata": null})).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = api.get(&path).await;
    assert!(body["data"]["metadata"].is_null(), "{body}");
}

#[tokio::test]
async fn credentials_refuse_fields_they_do_not_know() {
    let api = api().await;
    let permissions = json!({"event:*": ["create"]});
    for (path, body) in [
        (
            "/v1/sessions",
            json!({"permissions": permissions, "expires_in_seconds": 60}),
        ),
        (
            "/v1/service-keys",
            json!({"name": "k", "permissions": permissions, "expires": 60}),
        ),
    ] {
        let (status, body) = api.call("POST", path, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
        let (_, listed) = api.get(path).await;
        assert_eq!(listed["pagination"]["total"], 0, "{path}: {listed}");
    }
}

/// A session expires at an RFC 3339 `T` time in SQLite, which as text is later
/// than any `datetime('now')` of its last day.
#[tokio::test]
async fn an_expired_session_is_not_counted() {
    let api = api().await;
    let (status, body) = api
        .call(
            "POST",
            "/v1/sessions",
            json!({"permissions": {"event:*": ["create"]}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(api.get("/v1/sessions").await.1["pagination"]["total"], 1);
    let DatabasePool::Sqlite(pool) = api.db.as_ref() else {
        unreachable!("SQLite fixture");
    };
    sqlx::query("UPDATE session SET expires_at = ?")
        .bind(chrono::Utc::now() - chrono::Duration::seconds(2))
        .execute(pool)
        .await
        .unwrap();
    let (_, body) = api.get("/v1/sessions").await;
    assert_eq!(body["pagination"]["total"], 0, "{body}");
    assert_eq!(body["data"], json!([]));
}

#[tokio::test]
async fn run_filters_that_mean_nothing_are_refused() {
    let api = api().await;
    let (_, all) = api.get("/v1/runs").await;
    let total = all["pagination"]["total"].as_i64().unwrap();
    assert!(total > 0, "{all}");

    for query in ["time_range=all", "time_range=", "time_range=P7D"] {
        let (status, body) = api.get(&format!("/v1/runs?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(body["pagination"]["total"], total, "{query}");
    }
    for status in [
        "running",
        "succeeded",
        "failed",
        "cancelled",
        "pending_retry",
    ] {
        let (code, body) = api.get(&format!("/v1/runs?status={status}")).await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }
    for run_type in ["call", "event", "schedule", "run", "eval", "repl"] {
        let (code, body) = api.get(&format!("/v1/runs?type={run_type}")).await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }
    // Task runs are never listed, so naming their type matches nothing.
    let (status, body) = api.get("/v1/runs?type=task").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pagination"]["total"], 0);
    for (query, expected) in [
        ("time_range=7d", "P7D"),
        ("status=complete", "succeeded"),
        ("status=", "succeeded"),
        ("type=nope", "schedule"),
    ] {
        let (status, body) = api.get(&format!("/v1/runs?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_eq!(body["error"]["code"], "bad_request");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{query}: {message}");
    }
}

#[tokio::test]
async fn a_run_can_be_cancelled_until_it_ends() {
    let api = api().await;
    let DatabasePool::Sqlite(pool) = &*api.db else {
        unreachable!()
    };
    let run_id = Uuid::now_v7();
    Run::insert_run(
        &api.db,
        &run_id,
        &api.data.env_id,
        &api.data.stream_id,
        Some(&api.data.build_id),
        RunType::Call.as_id(),
        None,
        &api.data.user_id,
        None,
        None,
    )
    .await
    .unwrap();
    let path = format!("/v1/runs/{run_id}/cancel");

    // A key that may only read runs can't.
    let key_id = Uuid::now_v7();
    let (token, hash) = ApiKey::generate_api_key(&key_id).unwrap();
    ApiKey::insert_api_key(
        &api.db,
        &key_id,
        &api.data.env_id,
        "reader",
        &serde_json::from_str(&hash).unwrap(),
        &api.data.user_id,
        &json!({"run:*": ["read"]}),
    )
    .await
    .unwrap();
    let refused = Request::post(&path)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(api.send(refused).await.0, StatusCode::FORBIDDEN);

    for (reason, expected) in [
        (json!("x".repeat(501)), StatusCode::BAD_REQUEST),
        (json!(1), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (status, body) = api.call("POST", &path, json!({"reason": reason})).await;
        assert_eq!(status, expected, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("reason")
        );
    }
    assert!(
        hot::db::CancelRequest::recent(&api.db, chrono::Duration::hours(1))
            .await
            .unwrap()
            .is_empty()
    );

    // A worker stops a running one. Asking twice changes nothing.
    for body in [json!({"reason": "Not needed"}), Value::Null] {
        let (status, body) = api.call("POST", &path, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["status"], "running");
    }
    let requests = hot::db::CancelRequest::recent(&api.db, chrono::Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(requests[&run_id].0, "Not needed");

    // One that waits for its next retry is cancelled right away.
    sqlx::query("UPDATE run SET status_id = ? WHERE run_id = ?")
        .bind(hot::db::run::RunStatus::PendingRetry.as_id())
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
    let (env_id, stream_id) = (api.data.env_id, api.data.stream_id);
    let mut stream = api
        .pubsub
        .subscribe_in_env(env_id, stream_id)
        .await
        .unwrap();
    let mut env = api.pubsub.subscribe_env(env_id).await.unwrap();
    // A body of unknown length that turns out to be empty.
    let empty = futures::stream::iter([Ok::<_, std::io::Error>("")]);
    let request = api
        .request("POST", &path)
        .header("content-type", "application/json")
        .body(Body::from_stream(empty))
        .unwrap();
    let (status, _, body) = api.send(request).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["status"], "cancelled");
    // Nobody else tells subscribers of its end.
    let wait = std::time::Duration::from_secs(5);
    let event = tokio::time::timeout(wait, stream.next()).await.unwrap();
    let hot::stream::StreamNext::Event(hot::stream::StreamEvent::RunCancel {
        run_id: ended, ..
    }) = event
    else {
        panic!("not a cancelled run: {event:?}");
    };
    assert_eq!(ended, run_id);
    let event = tokio::time::timeout(wait, env.next()).await.unwrap();
    let Some(hot::stream::EnvEvent::RunCancel { run_id: ended, .. }) = event else {
        panic!("not a cancelled run: {event:?}");
    };
    assert_eq!(ended, run_id);

    let (status, body) = api.call("POST", &path, Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "run_not_active");

    // The run of a code task cancels the task, which knows its run only later.
    let task_id = Uuid::now_v7();
    Run::insert_run(
        &api.db,
        &task_id,
        &api.data.env_id,
        &api.data.stream_id,
        Some(&api.data.build_id),
        RunType::Task.as_id(),
        None,
        &api.data.user_id,
        None,
        None,
    )
    .await
    .unwrap();
    hot::db::Task::insert(
        &api.db,
        &task_id,
        &api.data.env_id,
        &api.data.stream_id,
        &api.data.build_id,
        None,
        "::demo/work",
        None,
        None,
        "code",
        60_000,
        None,
    )
    .await
    .unwrap();
    let path = format!("/v1/runs/{task_id}/cancel");
    let (status, body) = api.call("POST", &path, Value::Null).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let task = hot::db::Task::get(&api.db, &task_id).await.unwrap();
    assert_eq!(task.status, "cancelled");

    let unknown = format!("/v1/runs/{}/cancel", Uuid::now_v7());
    let (status, _) = api.call("POST", &unknown, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Runs start with an RFC 3339 `T` in SQLite, so comparing text would put every
/// run of the cutoff's day inside the range.
#[tokio::test]
async fn a_run_older_than_the_time_range_is_left_out() {
    let api = api().await;
    let (_, before) = api.get("/v1/runs?time_range=PT1H").await;
    for age in [30, 90] {
        Run::insert_run(
            &api.db,
            &Uuid::now_v7(),
            &api.data.env_id,
            &api.data.stream_id,
            Some(&api.data.build_id),
            RunType::Call.as_id(),
            None,
            &api.data.user_id,
            Some(chrono::Utc::now() - chrono::Duration::minutes(age)),
            None,
        )
        .await
        .unwrap();
    }
    let (_, after) = api.get("/v1/runs?time_range=PT1H").await;
    let total = |body: &Value| body["pagination"]["total"].as_i64().unwrap();
    assert_eq!(total(&after), total(&before) + 1);
    assert_eq!(
        after["data"].as_array().unwrap().len() as i64,
        total(&after)
    );
}

#[tokio::test]
async fn run_stats_add_up() {
    let api = api().await;
    for status in ["pending_retry", "failed", "failed"] {
        let run_id = Uuid::now_v7();
        Run::insert_run(
            &api.db,
            &run_id,
            &api.data.env_id,
            &api.data.stream_id,
            Some(&api.data.build_id),
            RunType::Call.as_id(),
            None,
            &api.data.user_id,
            None,
            None,
        )
        .await
        .unwrap();
        let DatabasePool::Sqlite(pool) = api.db.as_ref() else {
            unreachable!("SQLite fixture");
        };
        sqlx::query(
            "UPDATE run SET status_id = (SELECT status_id FROM run_status WHERE status = ?) \
             WHERE run_id = ?",
        )
        .bind(status)
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
    }
    let (status, body) = api.get("/v1/runs/stats").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stats = &body["data"];
    assert_eq!(stats["pending_retry"], 1, "{stats}");
    assert_eq!(stats["failed"], 2, "{stats}");
    let sum: i64 = [
        "running",
        "succeeded",
        "failed",
        "cancelled",
        "pending_retry",
    ]
    .iter()
    .map(|name| stats[name].as_i64().unwrap())
    .sum();
    assert_eq!(stats["total_runs"], sum, "{stats}");
}

#[tokio::test]
async fn creating_a_project_twice_changes_nothing() {
    let api = api().await;
    let (status, first) = api
        .call("POST", "/v1/projects", json!({"name": " billing "}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["data"]["name"], "billing");
    let id = first["data"]["project_id"].as_str().unwrap();

    let (status, again) = api
        .call("POST", "/v1/projects", json!({"name": "billing"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"], first["data"]);

    let (status, off) = api
        .call(
            "POST",
            &format!("/v1/projects/{id}/deactivate"),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert!(off["data"]["redeployed_build_id"].is_null());
    assert!(
        off["data"]
            .as_object()
            .unwrap()
            .contains_key("redeployed_build_id"),
        "{off}"
    );
    let (status, again) = api
        .call("POST", "/v1/projects", json!({"name": "billing"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"]["active"], false, "{again}");
}

#[tokio::test]
async fn a_new_project_name_must_be_addressable() {
    let api = api().await;
    let path = format!("/v1/projects/{}", api.data.project_id);
    for (problem, name) in [
        ("reads as an ID", "11111111-1111-4111-8111-111111111111"),
        ("has a slash", "a/b"),
        ("has a line break", "a\nb"),
        ("is empty", ""),
        ("is blank", "  "),
    ] {
        let (status, body) = api
            .call("POST", "/v1/projects", json!({"name": name}))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}: {body}");
        let (status, body) = api.call("PATCH", &path, json!({"name": name})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}: {body}");
    }
    // A project that already has such a name stays usable under it.
    Project::insert_project(
        &api.db,
        &Uuid::now_v7(),
        &api.data.env_id,
        "a/b",
        &api.data.user_id,
    )
    .await
    .unwrap();
    let (status, body) = api
        .call("POST", "/v1/projects", json!({"name": "a/b"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["data"]["project_id"].as_str().unwrap();
    let (status, body) = api
        .call(
            "PATCH",
            &format!("/v1/projects/{id}"),
            json!({"name": "a/b"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn an_update_keeps_the_description_it_does_not_name() {
    let api = api().await;
    let base = format!("/v1/projects/{}/context", api.data.project_id);
    let (status, body) = api
        .call(
            "POST",
            &base,
            json!({"key": "TOKEN", "value": "1", "description": "keep"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let path = format!("{base}/TOKEN");
    let (status, body) = api.call("PUT", &path, json!({"value": "2"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["description"], "keep");
    let (_, body) = api
        .call("PUT", &path, json!({"value": "2", "description": "new"}))
        .await;
    assert_eq!(body["data"]["description"], "new");
    let (_, body) = api
        .call("PUT", &path, json!({"value": "2", "description": null}))
        .await;
    assert!(body["data"]["description"].is_null(), "{body}");
}

#[tokio::test]
async fn an_event_type_has_a_length() {
    let api = api().await;
    let publish = async |event_type: String| {
        api.call(
            "POST",
            "/v1/events",
            json!({"event_type": event_type, "event_data": {}}),
        )
        .await
    };
    for event_type in [String::new(), "  ".into(), "é".repeat(256)] {
        let (status, body) = publish(event_type).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let (status, body) = publish("é".repeat(255)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn subscribing_with_an_event_id_again_starts_nothing_new() {
    let api = api().await;
    let body =
        json!({"event_id": Uuid::now_v7(), "event_type": "order:created", "event_data": {"n": 1}});
    let first = api.subscribe_with(body.clone()).await.unwrap();
    assert_eq!(first["event_id"], body["event_id"]);
    let again = api.subscribe_with(body.clone()).await.unwrap();
    assert_eq!(again["event_id"], first["event_id"]);
    assert_eq!(again["stream_id"], first["stream_id"]);
    let (_, events) = api.get("/v1/events").await;
    assert_eq!(events["pagination"]["total"], 1, "{events}");

    // The same publish through the plain endpoint is the same event too.
    let (status, posted) = api.call("POST", "/v1/events", body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{posted}");
    assert_eq!(posted["data"]["stream_id"], first["stream_id"]);
    let (_, events) = api.get("/v1/events").await;
    assert_eq!(events["pagination"]["total"], 1, "{events}");

    let mut other = body.clone();
    other["event_data"] = json!({"n": 2});
    let (status, error) = api.subscribe_with(other).await.unwrap_err();
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"]["code"], "event_id_conflict");
    let mut elsewhere = body.clone();
    elsewhere["stream_id"] = json!(Uuid::now_v7());
    let (status, error) = api.subscribe_with(elsewhere).await.unwrap_err();
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    let mut nil = body;
    nil["event_id"] = json!(Uuid::nil());
    let (status, error) = api.subscribe_with(nil).await.unwrap_err();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
}

/// An event published on its own can be picked up by a subscriber later.
#[tokio::test]
async fn subscribing_joins_the_stream_of_a_published_event() {
    let api = api().await;
    let body =
        json!({"event_id": Uuid::now_v7(), "event_type": "order:created", "event_data": {"n": 1}});
    let (status, posted) = api.call("POST", "/v1/events", body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{posted}");
    let joined = api.subscribe_with(body).await.unwrap();
    assert_eq!(joined["stream_id"], posted["data"]["stream_id"]);
}

#[tokio::test]
async fn an_upload_must_match_its_manifest() {
    let api = api().await;
    let file = bundle(r#"{"hot.bundle.demo": {"bundle_hash": "abc"}}"#);
    let id = Uuid::now_v7();

    let (status, body) = api.upload(id, "wrong", &file).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "build_hash_mismatch");
    let (status, body) = api.upload(id, "abc", b"not a zip").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(Build::get_build(&api.db, &id).await.is_err());

    // An upload doesn't bring an inactive project back; a deploy does.
    Project::toggle_active(&api.db, &api.data.project_id, false, &api.data.user_id)
        .await
        .unwrap();
    let (status, body) = api.upload(id, "abc", &file).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let active = async || {
        Project::get_project_including_inactive(&api.db, &api.data.project_id)
            .await
            .unwrap()
            .active
    };
    assert!(!active().await);
    let (status, body) = api.upload(id, "abc", &file).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Reusing the ID for other contents would silently keep the old ones.
    let other = bundle(r#"{"hot.bundle.demo": {"bundle_hash": "def"}}"#);
    let (status, body) = api.upload(id, "def", &other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "conflict");
    assert!(!active().await);

    // The file's SHA-256 names the same contents as the manifest's hash does.
    let sha256 = hex::encode(sha2::Sha256::digest(&file));
    for hash in [sha256.to_string(), format!("sha256:{sha256}")] {
        let (status, body) = api.upload(Uuid::now_v7(), &hash, &file).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = api.upload(id, &hash, &file).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    // Bundles from before the manifest recorded a hash still upload.
    let unmarked = bundle(r#"{"hot.bundle.demo": {}}"#);
    let (status, body) = api.upload(Uuid::now_v7(), "any", &unmarked).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let deploy = format!("/v1/projects/{}/builds/{id}/deploy", api.data.project_id);
    let (status, body) = api.call("POST", &deploy, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(active().await);
}

#[tokio::test]
async fn a_missing_bundle_is_not_found() {
    let api = api().await;
    let id = Uuid::now_v7();
    Build::insert_build(
        &api.db,
        &id,
        &api.data.project_id,
        "abc",
        1,
        Build::BUILD_TYPE_BUNDLE,
        &api.data.user_id,
    )
    .await
    .unwrap();
    let base = format!("/v1/projects/{}/builds", api.data.project_id);
    for (method, path) in [
        ("POST", format!("{base}/{id}/deploy")),
        ("GET", format!("{base}/{id}/download")),
    ] {
        let (status, body) = api.call(method, &path, Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(body["error"]["message"], "Build bundle not found");
    }
}

#[tokio::test]
async fn a_missing_build_is_named_once() {
    let api = api().await;
    let (_, body) = api
        .call("POST", "/v1/projects", json!({"name": "empty"}))
        .await;
    let id = body["data"]["project_id"].as_str().unwrap();
    for (which, message) in [
        ("deployed", "Deployed build not found"),
        ("live", "Live build not found"),
    ] {
        let (status, body) = api.get(&format!("/v1/projects/{id}/builds/{which}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["message"], message);
    }
}

/// A Streamable HTTP client asks for this stream when it has connected. A 401
/// would make it sign in again, every time, and an old HTTP+SSE client learns
/// here that its transport is gone.
#[tokio::test]
async fn an_mcp_client_is_told_there_is_no_event_stream() {
    let api = api().await;
    for path in ["/mcp/org/production/weather", "/mcp/weather"] {
        for credential in [None, Some(api.token.as_str()), Some("a.b.c")] {
            let mut request = Request::get(path)
                .header("host", "localhost")
                .header("accept", "text/event-stream");
            if let Some(credential) = credential {
                request = request.header("authorization", format!("Bearer {credential}"));
            }
            let (status, headers, _) = api.send(request.body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
            assert_eq!(headers["allow"], "POST", "{path}");
            assert!(!headers.contains_key("www-authenticate"), "{path}");
        }
    }
    let messages = "/mcp/org/production/weather/messages?sessionId=0";
    let (status, _) = api.call("POST", messages, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
