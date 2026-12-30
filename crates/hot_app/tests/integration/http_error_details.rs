//! A failed database call must not show the database's own error text in the app.

use axum::http::StatusCode;
use hot::db::{Build, DatabasePool, insert_test_data};
use hot::val;
use hot_app::test_support::{TestClient, TestResponse};

/// The text every statement blocked by [`block`] fails with.
const RAW: &str = "raw database text";

/// A signed-in client, and the query that names its organization and environment for a form post.
async fn signed_in() -> (TestClient, String) {
    let conf = val!({"app": {"host": "localhost", "port": 4680}});
    let mut client = TestClient::new_with_conf(conf).await;
    let test_data = insert_test_data(client.db()).await.expect("test data");
    client.login_as(&test_data.user_id);
    let scope = format!("?org_id={}&env_id={}", test_data.org_id, test_data.env_id);
    (client, scope)
}

async fn execute(client: &TestClient, sql: String) {
    let DatabasePool::Sqlite(pool) = client.db().as_ref() else {
        panic!("tests run on SQLite");
    };
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .expect("test SQL");
}

/// Make every `operation` (INSERT, UPDATE) on `table` fail.
async fn block(client: &TestClient, operation: &str, table: &str) {
    execute(
        client,
        format!(
            "CREATE TRIGGER block_{operation}_{table} BEFORE {operation} ON \"{table}\" \
             BEGIN SELECT RAISE(ABORT, '{RAW}'); END"
        ),
    )
    .await;
}

fn assert_shows(response: &TestResponse, status: StatusCode, message: &str) {
    response.assert_status(status);
    assert!(response.body.contains(message), "{}", response.body);
    assert!(!response.body.contains(RAW), "{}", response.body);
}

#[tokio::test]
async fn failed_account_updates_show_no_database_details() {
    let (mut client, scope) = signed_in().await;
    block(&client, "UPDATE", "user").await;

    let response = client
        .post_form(&format!("/account{scope}"), &[("name", "New Name")])
        .await;
    assert_shows(
        &response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to update name",
    );

    let response = client
        .post_form(
            &format!("/account/notifications{scope}"),
            &[("alerts", "on")],
        )
        .await;
    assert_shows(
        &response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to update notification preferences",
    );
}

#[tokio::test]
async fn a_context_variable_that_cannot_be_saved_says_why_without_database_details() {
    let (mut client, scope) = signed_in().await;
    let new = format!("/contexts/env/new{scope}");
    let form = [("key", "greeting"), ("value", "\"hi\"")];

    let response = client.post_form(&new, &form).await;
    response.assert_redirect_to("/contexts");
    let response = client.post_form(&new, &form).await;
    assert_shows(
        &response,
        StatusCode::OK,
        "A context variable with this key already exists",
    );
    assert!(!response.body.contains("UNIQUE constraint"));

    block(&client, "INSERT", "context").await;
    let response = client
        .post_form(&new, &[("key", "other"), ("value", "1")])
        .await;
    assert_shows(
        &response,
        StatusCode::OK,
        "Failed to create the context variable",
    );
}

#[tokio::test]
async fn the_stores_page_shows_no_database_details() {
    let (mut client, _) = signed_in().await;
    execute(
        &client,
        "ALTER TABLE store_map RENAME TO store_map_away".to_string(),
    )
    .await;

    let response = client.get("/stores").await;
    assert_shows(&response, StatusCode::OK, "Failed to load stores");
    assert!(!response.body.contains("no such table"));
}

#[tokio::test]
async fn the_builds_page_shows_no_queue_details() {
    let conf = val!({
        "app": {"host": "localhost", "port": 4680},
        "queue": {"type": "redis"},
        "redis": {"uri": "redis://127.0.0.1:1"}
    });
    let mut client = TestClient::new_with_conf(conf).await;
    let data = insert_test_data(client.db()).await.expect("test data");
    client.login_as(&data.user_id);
    let build_id = uuid::Uuid::now_v7();
    Build::insert_build(
        client.db(),
        &build_id,
        &data.project_id,
        "bundle",
        1,
        Build::BUILD_TYPE_BUNDLE,
        &data.user_id,
    )
    .await
    .unwrap();

    let builds = "/projects/test-project/builds";
    let deploy = format!(
        "{builds}/{build_id}/deploy?org_id={}&env_id={}",
        data.org_id, data.env_id
    );
    client
        .post_form(&deploy, &[])
        .await
        .assert_redirect_to(builds);

    let response = client.get(builds).await;
    assert_shows(&response, StatusCode::OK, Build::DEPLOYMENT_NOT_QUEUED);
    assert!(!response.body.contains("Redis"), "{}", response.body);
}
