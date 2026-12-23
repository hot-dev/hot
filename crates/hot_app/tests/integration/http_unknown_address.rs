//! What an address that no page serves answers.
use super::http_signup_flow::hot_cloud_billing_conf;
use axum::http::StatusCode;
use hot::db::insert_test_data;
use hot_app::test_support::TestClient;

const PAGE: &[(&str, &str)] = &[("Accept", "text/html"), ("Sec-Fetch-Mode", "navigate")];

#[tokio::test]
async fn a_signed_in_person_gets_the_error_page_inside_the_app() {
    let mut client = TestClient::new().await;
    let td = insert_test_data(client.db()).await.unwrap();
    client.login_as(&td.user_id);
    let page = client.get_with_headers("/no-such-page", PAGE).await;
    page.assert_status(StatusCode::NOT_FOUND);
    assert!(page.body.contains("<main"), "{}", page.body);
    assert!(page.body.contains("href=\"/runs\""), "{}", page.body);
    assert!(page.body.contains("Not found"), "{}", page.body);
}

#[tokio::test]
async fn a_signed_out_person_gets_a_public_error_page() {
    // Local development signs in by itself, so use a setup that doesn't.
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;
    let page = client.get_with_headers("/no-such-page", PAGE).await;
    page.assert_status(StatusCode::NOT_FOUND);
    assert!(
        page.body.contains("Nothing exists at this address."),
        "{}",
        page.body
    );
    assert!(!page.body.contains("href=\"/runs\""), "{}", page.body);
}

#[tokio::test]
async fn scripts_and_assets_get_a_bare_404() {
    let mut client = TestClient::new().await;
    for headers in [
        &[("Accept", "application/json")][..],
        &[("Accept", "text/html"), ("HX-Request", "true")][..],
    ] {
        let response = client.get_with_headers("/no-such-page", headers).await;
        response.assert_status(StatusCode::NOT_FOUND);
        assert!(response.body.is_empty(), "{}", response.body);
    }
}
