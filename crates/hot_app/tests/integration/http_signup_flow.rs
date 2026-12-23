//! HTTP-level integration tests for the signup → verify → claim-handle flow.
//!
//! Drives the real Axum router via `hot_app::test_support`, exercising every
//! handler hop a browser would traverse and asserting the redirect chain that
//! hands the user off to claim-handle and billing.
//!
//! These tests *complement* `signup_flow.rs` (DB-layer slug tests) by
//! verifying the full request/response contract end-to-end.

use chrono::{Duration, Utc};
use hot::db::{DatabasePool, EmailVerification};
use hot::val;
use hot_app::test_support::TestClient;
use uuid::Uuid;

/// Helpers
async fn read_pending_token(db: &DatabasePool, email: &str) -> String {
    let verification = EmailVerification::get_pending_by_email(db, email)
        .await
        .expect("query failed")
        .expect("no pending verification for email");
    verification.verification_token
}

async fn confirm_email(
    client: &mut TestClient,
    token: &str,
) -> hot_app::test_support::TestResponse {
    let form_token = client.prime_csrf();
    client
        .post_form(
            "/verify-email",
            &[("token", token), ("form_token", &form_token)],
        )
        .await
}

/// Build a signup form. `form_token` must come from `client.prime_csrf()`
/// (CSRF double-submit: the cookie and the field have to match).
fn submit_signup(email: &str, form_token: String) -> Vec<(&'static str, String)> {
    vec![
        ("email", email.to_string()),
        ("password", "supersecret123".to_string()),
        ("name", "Alice Example".to_string()),
        ("website", String::new()), // honeypot (empty = human)
        ("form_token", form_token),
    ]
}

/// Convert `Vec<(&'static str, String)>` into the `&[(&str, &str)]` shape
/// expected by `TestClient::post_form`.
fn as_form_slice<'a>(form: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
    form.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

pub(crate) fn hot_cloud_billing_conf() -> hot::val::Val {
    val!({
        "app": {
            "host": "localhost",
            "port": 4680
        },
        "product": {
            "experience": "hot-cloud"
        },
        "billing": {
            "enabled": true
        }
    })
}

fn conf_with_signup_email_limit(max: i64) -> hot::val::Val {
    val!({
        "app": {
            "host": "localhost",
            "port": 4680,
            "abuse-limits": {
                "signup-email": {
                    "max": max,
                    "window-secs": 60,
                },
            },
        },
    })
}

// ---------------------------------------------------------------------------
// Signup → pending verification row
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hot_cloud_signup_without_plan_redirects_to_plan_picker() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;

    let resp = client.get("/signup").await;

    resp.assert_redirect_to("/signup/plans");
}

#[tokio::test]
async fn hot_cloud_signup_post_without_plan_is_rejected() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    let resp = client.post_form("/signup", &as_form_slice(&form)).await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("Please choose a plan"),
        "expected no-plan signup error, body snippet = {}",
        resp.body.chars().take(400).collect::<String>()
    );

    let pending = EmailVerification::get_pending_by_email(client.db(), "alice@example.com")
        .await
        .expect("query");
    assert!(
        pending.is_none(),
        "no-plan Hot Cloud signup must not create a verification row"
    );
}

#[tokio::test]
async fn signup_creates_pending_verification_and_renders_check_email() {
    let mut client = TestClient::new().await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    let resp = client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("alice@example.com"),
        "check-email page should echo the submitted email, body was: {}",
        resp.body.chars().take(300).collect::<String>()
    );

    let verification = EmailVerification::get_pending_by_email(client.db(), "alice@example.com")
        .await
        .expect("query")
        .expect("pending verification row");
    assert_eq!(verification.plan.as_deref(), Some("hot-free"));
    assert!(verification.expires_at > Utc::now() + Duration::hours(23));
}

#[tokio::test]
async fn duplicate_signup_reshows_check_email_page() {
    let mut client = TestClient::new().await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await
        .assert_status(axum::http::StatusCode::OK);

    // Submitting again with the same email must not create a second row and
    // should re-show the check-email page.
    let form2 = submit_signup("alice@example.com", client.prime_csrf());
    let resp = client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form2),
        )
        .await;
    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("alice@example.com"),
        "expected check-email page on duplicate signup"
    );
}

#[tokio::test]
async fn signup_post_without_csrf_token_is_rejected() {
    let mut client = TestClient::new().await;

    // No prime_csrf(): neither the cookie nor the field is present.
    let form = vec![
        ("email", "alice@example.com".to_string()),
        ("password", "supersecret123".to_string()),
        ("name", "Alice Example".to_string()),
        ("website", String::new()),
    ];
    let resp = client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("session expired") || resp.body.contains("try submitting"),
        "missing CSRF token must re-render the form with an error, got: {}",
        resp.body.chars().take(400).collect::<String>()
    );
    assert!(
        EmailVerification::get_pending_by_email(client.db(), "alice@example.com")
            .await
            .expect("query")
            .is_none(),
        "no verification row may be created without a valid CSRF token"
    );
}

#[tokio::test]
async fn signup_per_email_limit_blocks_after_expired_pending_attempt() {
    let mut client = TestClient::new_with_conf(conf_with_signup_email_limit(1)).await;
    let email = format!("limit-{}@example.com", Uuid::now_v7());

    let form = submit_signup(&email, client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await
        .assert_status(axum::http::StatusCode::OK);

    let verification = EmailVerification::get_pending_by_email(client.db(), &email)
        .await
        .expect("query")
        .expect("pending row");
    EmailVerification::mark_expired(client.db(), &verification.verification_id)
        .await
        .expect("expire pending row");

    let form2 = submit_signup(&email, client.prime_csrf());
    let resp = client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form2),
        )
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("Too many signup attempts"),
        "expected per-email signup limiter, got: {}",
        resp.body.chars().take(500).collect::<String>()
    );
}

#[tokio::test]
async fn duplicate_email_signup_offers_signin_link() {
    let mut client = TestClient::new().await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "alice@example.com",
        Some("Alice"),
        Some(&user_id),
    )
    .await
    .expect("insert user");

    let form = submit_signup("alice@example.com", client.prime_csrf());
    let resp = client
        .post_form(
            "/signup?invite_code=test-invite-code&plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("already exists"),
        "expected duplicate-email error"
    );
    assert!(
        resp.body.contains("Sign in instead")
            && resp.body.contains("/signin?invite_code=test-invite-code")
            && resp.body.contains("plan=hot-free")
            && resp.body.contains("billing=monthly"),
        "duplicate-email error must link to signin preserving invite and plan params, got: {}",
        resp.body.chars().take(600).collect::<String>()
    );
}

// ---------------------------------------------------------------------------
// Invite fast path: matching email skips verification entirely
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invite_signup_with_matching_email_skips_verification() {
    let mut client = TestClient::new().await;

    // Org admin invites bob@example.com.
    let admin_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &admin_id,
        "admin@example.com",
        Some("Admin"),
        Some(&admin_id),
    )
    .await
    .expect("insert admin");
    let org_id =
        hot_app::handlers::create_org(client.db(), &admin_id, "Acme", "acme", "organization")
            .await
            .expect("create org");
    hot::db::Invite::insert_invite(
        client.db(),
        &Uuid::now_v7(),
        "test-invite-code",
        "bob@example.com",
        &org_id,
        1,
        &admin_id,
        Utc::now() + Duration::days(7),
    )
    .await
    .expect("insert invite");

    // Bob signs up with the exact invite email: no verification email, he is
    // signed in immediately and lands in the org.
    let form = vec![
        ("email", "bob@example.com".to_string()),
        ("password", "supersecret123".to_string()),
        ("name", "Bob Example".to_string()),
        ("website", String::new()),
        ("form_token", client.prime_csrf()),
    ];
    let resp = client
        .post_form(
            "/signup?invite_code=test-invite-code",
            &as_form_slice(&form),
        )
        .await;

    assert!(
        resp.status.is_redirection(),
        "matching-email invite signup should redirect (logged in), got {}: {}",
        resp.status,
        resp.body.chars().take(300).collect::<String>()
    );
    assert!(
        client.cookies().get("hot_auth_token").is_some(),
        "invite fast path must set the session cookie"
    );
    assert!(
        EmailVerification::get_pending_by_email(client.db(), "bob@example.com")
            .await
            .expect("query")
            .is_none(),
        "no pending verification row may exist for the invite fast path"
    );

    // Bob is a member of the org.
    let bob = hot::db::User::get_user_by_email(client.db(), "bob@example.com")
        .await
        .expect("bob exists");
    let orgs = hot::db::org::Org::get_orgs_by_user(client.db(), &bob.user_id)
        .await
        .expect("query orgs");
    assert!(
        orgs.iter().any(|o| o.org_id == org_id),
        "invite fast path must add the user to the inviting org"
    );
}

#[tokio::test]
async fn invite_signup_with_mismatched_email_falls_back_to_verification() {
    let mut client = TestClient::new().await;

    let admin_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &admin_id,
        "admin2@example.com",
        Some("Admin"),
        Some(&admin_id),
    )
    .await
    .expect("insert admin");
    let org_id =
        hot_app::handlers::create_org(client.db(), &admin_id, "Bcme", "bcme", "organization")
            .await
            .expect("create org");
    hot::db::Invite::insert_invite(
        client.db(),
        &Uuid::now_v7(),
        "mismatch-invite-code",
        "carol@example.com",
        &org_id,
        1,
        &admin_id,
        Utc::now() + Duration::days(7),
    )
    .await
    .expect("insert invite");

    // Signing up with a DIFFERENT email goes through normal verification.
    let form = vec![
        ("email", "mallory@example.com".to_string()),
        ("password", "supersecret123".to_string()),
        ("name", "Mallory".to_string()),
        ("website", String::new()),
        ("form_token", client.prime_csrf()),
    ];
    let resp = client
        .post_form(
            "/signup?invite_code=mismatch-invite-code",
            &as_form_slice(&form),
        )
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        client.cookies().get("hot_auth_token").is_none(),
        "mismatched invite email must NOT be signed in directly"
    );
    assert!(
        EmailVerification::get_pending_by_email(client.db(), "mallory@example.com")
            .await
            .expect("query")
            .is_some(),
        "mismatched invite email must go through email verification"
    );
}

// ---------------------------------------------------------------------------
// Rate limiting & resend cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn signin_is_rate_limited_per_email() {
    let mut client = TestClient::new().await;

    // Unique email so the process-wide limiter doesn't collide with other
    // tests in this binary.
    let email = format!("ratelimit-{}@example.com", Uuid::now_v7());

    let mut last_body = String::new();
    // SIGNIN_MAX_PER_EMAIL is 10; the 11th attempt must be limited.
    for _ in 0..11 {
        let token = client.prime_csrf();
        let form = vec![
            ("email", email.clone()),
            ("password", "wrong-password".to_string()),
            ("form_token", token),
        ];
        let resp = client.post_form("/signin", &as_form_slice(&form)).await;
        last_body = resp.body;
    }

    assert!(
        last_body.contains("Too many sign-in attempts"),
        "11th signin for one email must be rate limited, got: {}",
        last_body.chars().take(400).collect::<String>()
    );
}

#[tokio::test]
async fn resend_cap_renders_explicit_messaging() {
    let mut client = TestClient::new().await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    // Exhaust the per-row resend cap (5 attempts).
    let verification = EmailVerification::get_pending_by_email(client.db(), "alice@example.com")
        .await
        .expect("query")
        .expect("pending row");
    for _ in 0..5 {
        EmailVerification::increment_attempts(client.db(), &verification.verification_id)
            .await
            .expect("increment attempts");
    }

    let token = client.prime_csrf();
    let resp = client
        .post_form(
            "/resend-verification",
            &[
                ("email", "alice@example.com"),
                ("form_token", token.as_str()),
            ],
        )
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("resend limit"),
        "capped resend must explain the limit instead of silently re-showing \
         the page, got: {}",
        resp.body.chars().take(400).collect::<String>()
    );
    assert!(
        !resp.body.contains("Resend verification email"),
        "the resend button should be hidden once the cap is reached"
    );
}

#[tokio::test]
async fn resend_without_csrf_rerenders_with_fresh_retry_form() {
    let mut client = TestClient::new().await;

    let form = submit_signup("csrf-resend@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    let verification =
        EmailVerification::get_pending_by_email(client.db(), "csrf-resend@example.com")
            .await
            .expect("query")
            .expect("pending row");
    assert_eq!(verification.attempts, 0);

    client.clear_cookies();
    let resp = client
        .post_form(
            "/resend-verification",
            &[("email", "csrf-resend@example.com")],
        )
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("Resend verification email")
            && resp.body.contains("name=\"form_token\""),
        "missing-CSRF resend should show a fresh retry form, got: {}",
        resp.body.chars().take(500).collect::<String>()
    );

    let verification =
        EmailVerification::get_pending_by_email(client.db(), "csrf-resend@example.com")
            .await
            .expect("query")
            .expect("pending row");
    assert_eq!(
        verification.attempts, 0,
        "CSRF-invalid resend must not consume DB resend attempts"
    );
}

// ---------------------------------------------------------------------------
// Happy path: verify → claim-handle (handles are claimed post-verification)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn verify_happy_path_logs_in_and_redirects_to_claim_handle() {
    let mut client = TestClient::new().await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await
        .assert_status(axum::http::StatusCode::OK);

    let token = read_pending_token(client.db(), "alice@example.com").await;

    // GET is scanner-safe and does not authenticate.
    let preview = client.get(&format!("/verify-email?token={}", token)).await;
    preview.assert_status(axum::http::StatusCode::OK);
    assert!(client.cookies().get("hot_auth_token").is_none());

    // Explicit confirmation logs in and preserves the plan params.
    let verify_resp = confirm_email(&mut client, &token).await;
    verify_resp.assert_redirect_to("/claim-handle?plan=hot-free&billing=monthly");

    // JWT cookie should now be set so the user is logged in on the next hop.
    assert!(
        client.cookies().get("hot_auth_token").is_some(),
        "expected hot_auth_token cookie after verify, jar = {:?}",
        client.cookies()
    );

    // User exists but has no org yet — the handle hasn't been claimed.
    let alice = hot::db::User::get_user_by_email(client.db(), "alice@example.com")
        .await
        .expect("alice user");
    let orgs = hot::db::org::Org::get_orgs_by_user(client.db(), &alice.user_id)
        .await
        .expect("query orgs");
    assert!(orgs.is_empty(), "no org should exist before claim-handle");
}

// ---------------------------------------------------------------------------
// Claim-handle POST → billing checkout
// ---------------------------------------------------------------------------

#[tokio::test]
async fn claim_handle_post_creates_org_and_redirects_to_billing() {
    let mut client = TestClient::new().await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    let token = read_pending_token(client.db(), "alice@example.com").await;
    confirm_email(&mut client, &token).await;

    // Alice claims her handle.
    let claim_form = vec![
        ("account_type", "individual".to_string()),
        ("org_name", String::new()),
        ("org_slug", "alice".to_string()),
    ];
    let claim_resp = client
        .post_form(
            "/claim-handle?plan=hot-free&billing=monthly",
            &as_form_slice(&claim_form),
        )
        .await;

    // Slug-scoped redirect — never bounce through /billing/create-checkout-form.
    claim_resp.assert_redirect_to("/@alice/billing/checkout?plan=hot-free&billing=monthly");

    // And the org really got created.
    let org = hot::db::org::Org::get_org_by_slug(client.db(), "alice")
        .await
        .expect("alice org should exist");
    assert_eq!(org.slug, "alice");
    assert_eq!(org.org_type, "individual");
}

#[tokio::test]
async fn claim_handle_suggests_alternative_when_slug_taken() {
    let mut client = TestClient::new().await;

    // Someone already owns "alice".
    let other_user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &other_user_id,
        "sneaky@example.com",
        Some("Sneaky"),
        Some(&other_user_id),
    )
    .await
    .expect("insert other user");
    hot_app::handlers::create_org(client.db(), &other_user_id, "Sneaky", "alice", "individual")
        .await
        .expect("create_org for squatter");

    // Alice signs up, verifies, then tries to claim "alice".
    let form = submit_signup("alice@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;
    let token = read_pending_token(client.db(), "alice@example.com").await;
    confirm_email(&mut client, &token).await;

    let claim_form = vec![
        ("account_type", "individual".to_string()),
        ("org_name", String::new()),
        ("org_slug", "alice".to_string()),
    ];
    let claim_resp = client
        .post_form(
            "/claim-handle?plan=hot-free&billing=monthly",
            &as_form_slice(&claim_form),
        )
        .await;

    // Form re-renders with an alternative suggestion — never echoes the
    // taken slug as the suggestion.
    claim_resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        claim_resp.body.contains("alice-2"),
        "expected suggestion `alice-2` in claim-handle error body; got snippet = {}",
        claim_resp.body.chars().take(400).collect::<String>()
    );
}

// ---------------------------------------------------------------------------
// One-time verify: scanners can GET, only one POST authenticates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn verify_link_requires_post_and_is_consumed_once() {
    let mut client = TestClient::new().await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    let token = read_pending_token(client.db(), "alice@example.com").await;

    let scanner_get = client.get(&format!("/verify-email?token={}", token)).await;
    scanner_get.assert_status(axum::http::StatusCode::OK);
    assert!(client.cookies().get("hot_auth_token").is_none());

    // A cross-site form cannot turn a stolen email token into a login CSRF.
    let csrf_attempt = client
        .post_form("/verify-email", &[("token", &token)])
        .await;
    csrf_attempt.assert_status(axum::http::StatusCode::OK);
    assert!(csrf_attempt.body.contains("Invalid confirmation"));
    assert!(client.cookies().get("hot_auth_token").is_none());

    // First explicit confirmation creates the user and logs in.
    let first = confirm_email(&mut client, &token).await;
    first.assert_redirect_to("/claim-handle?plan=hot-free&billing=monthly");

    client.clear_cookies();
    let second = confirm_email(&mut client, &token).await;
    second.assert_status(axum::http::StatusCode::OK);
    assert!(second.body.contains("already been used"));
    assert!(client.cookies().get("hot_auth_token").is_none());
}

/// A verified token whose verification window has passed must NOT act as a
/// login link anymore — the idempotent re-login is only for the original
/// window (mail scanners / second browsers), not a permanent credential.
#[tokio::test]
async fn expired_verified_token_no_longer_logs_in() {
    let mut client = TestClient::new().await;

    let form = submit_signup("alice@example.com", client.prime_csrf());
    client
        .post_form(
            "/signup?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    let token = read_pending_token(client.db(), "alice@example.com").await;
    confirm_email(&mut client, &token)
        .await
        .assert_redirect_to("/claim-handle?plan=hot-free&billing=monthly");

    // Force-expire the (now verified) verification row.
    let verification = EmailVerification::get_by_token(client.db(), &token)
        .await
        .expect("verification row");
    EmailVerification::update_token(
        client.db(),
        &verification.verification_id,
        &token,
        Utc::now() - Duration::hours(1),
    )
    .await
    .expect("force-expire");

    // Clear the session and re-click the link.
    client.clear_cookies();
    let resp = client.get(&format!("/verify-email?token={}", token)).await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.contains("Please sign in"),
        "expired verified token must render an error, not log in. Body: {}",
        resp.body.chars().take(300).collect::<String>()
    );
    assert!(
        client.cookies().get("hot_auth_token").is_none(),
        "no session cookie may be issued for an expired verified token"
    );
}

// ---------------------------------------------------------------------------
// Orphan recovery: user owns an `org` row but has no `org_user` membership
// ---------------------------------------------------------------------------

/// Regression for orphaned org recovery. `create_org` is idempotent for
/// owned slugs (adopts them) and `claim_handle_post_handler` adopts the
/// owned org directly, heals the missing `org_user` link, and forwards to
/// billing.
#[tokio::test]
async fn claim_handle_adopts_orphan_org_owned_by_user() {
    let mut client = TestClient::new().await;

    // Insert the user directly — we're simulating a partial signup where
    // the user exists but the org_user link was never made.
    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "alice@example.com",
        Some("Alice"),
        Some(&user_id),
    )
    .await
    .expect("insert user");

    // Insert the orphan `org` row. Note: only `insert_org`, no `insert_org_user`.
    let orphan_org_id = Uuid::now_v7();
    hot::db::org::Org::insert_org(
        client.db(),
        &orphan_org_id,
        "Alice",
        "alice",
        "individual",
        &user_id,
    )
    .await
    .expect("insert orphan org");

    // Sanity: the user currently has NO orgs (no org_user row).
    let pre_orgs = hot::db::org::Org::get_orgs_by_user(client.db(), &user_id)
        .await
        .expect("query orgs");
    assert!(
        pre_orgs.is_empty(),
        "orphan org must be invisible via membership"
    );

    // Alice is logged in but session.current_org is None.
    client.login_as(&user_id);

    // POST /claim-handle with the slug she already "owns" as an orphan.
    let form = vec![
        ("account_type", "individual".to_string()),
        ("org_name", String::new()),
        ("org_slug", "alice".to_string()),
    ];
    let resp = client
        .post_form(
            "/claim-handle?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;

    // Must redirect to billing, NOT show a "taken / try alice-2" error.
    resp.assert_redirect_to("/@alice/billing/checkout?plan=hot-free&billing=monthly");

    // org_user link was healed.
    let post_orgs = hot::db::org::Org::get_orgs_by_user(client.db(), &user_id)
        .await
        .expect("query orgs");
    assert_eq!(
        post_orgs.len(),
        1,
        "orphan org should now be linked to the user"
    );
    assert_eq!(post_orgs[0].slug, "alice");
    assert_eq!(post_orgs[0].org_id, orphan_org_id);

    // The org's id is unchanged — we adopted the existing row, not created
    // a new one.
    let current = hot::db::org::Org::get_org_by_slug(client.db(), "alice")
        .await
        .unwrap();
    assert_eq!(current.org_id, orphan_org_id);
}

/// Creating an org once is not a standing grant: a creator who was removed
/// while other members remain must not rejoin it through /claim-handle.
#[tokio::test]
async fn claim_handle_does_not_readopt_an_org_the_creator_was_removed_from() {
    let mut client = TestClient::new().await;
    let creator_id = Uuid::now_v7();
    let member_id = Uuid::now_v7();
    for (user_id, email) in [
        (creator_id, "alice@example.com"),
        (member_id, "bob@example.com"),
    ] {
        hot::db::User::insert_user(client.db(), &user_id, email, None, Some(&user_id))
            .await
            .expect("insert user");
    }
    let org_id = Uuid::now_v7();
    hot::db::org::Org::insert_org(
        client.db(),
        &org_id,
        "Alice",
        "alice",
        "organization",
        &creator_id,
    )
    .await
    .expect("insert org");
    hot::db::org::OrgUser::insert_org_user(
        client.db(),
        &Uuid::now_v7(),
        &org_id,
        &member_id,
        Some(2),
        &member_id,
    )
    .await
    .expect("insert remaining member");

    client.login_as(&creator_id);
    let form = vec![
        ("account_type", "organization".to_string()),
        ("org_name", "Alice".to_string()),
        ("org_slug", "alice".to_string()),
    ];
    let resp = client
        .post_form(
            "/claim-handle?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;
    assert_ne!(
        resp.location(),
        Some("/@alice/billing/checkout?plan=hot-free&billing=monthly")
    );
    let orgs = hot::db::org::Org::get_orgs_by_user(client.db(), &creator_id)
        .await
        .expect("query orgs");
    assert!(
        orgs.iter().all(|org| org.org_id != org_id),
        "the removed creator must not regain membership"
    );
}

/// Companion: if the user submits /claim-handle for a slug they already own
/// AND have a proper membership for (i.e. back-button after a successful
/// claim), just forward to billing — no duplicate insert, no error.
#[tokio::test]
async fn claim_handle_is_idempotent_for_already_owned_slug() {
    let mut client = TestClient::new().await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "alice@example.com",
        Some("Alice"),
        Some(&user_id),
    )
    .await
    .expect("insert user");

    // Full, healthy org — including the org_user membership.
    let org_id =
        hot_app::handlers::create_org(client.db(), &user_id, "Alice", "alice", "individual")
            .await
            .expect("create_org");

    // Simulate a stale browser tab: logged in, but no `hot_current_org`
    // cookie. session_middleware will fall back to `user_orgs.first()`, so
    // current_org WILL resolve. The /claim-handle GET should forward
    // straight to billing.
    client.login_as(&user_id);

    let resp = client
        .get("/claim-handle?plan=hot-free&billing=monthly")
        .await;
    resp.assert_redirect_to("/@alice/billing/checkout?plan=hot-free&billing=monthly");

    // And POST does the same — idempotent even without current_org
    // resolving for some reason.
    let form = vec![
        ("account_type", "individual".to_string()),
        ("org_name", String::new()),
        ("org_slug", "alice".to_string()),
    ];
    let resp = client
        .post_form(
            "/claim-handle?plan=hot-free&billing=monthly",
            &as_form_slice(&form),
        )
        .await;
    resp.assert_redirect_to("/@alice/billing/checkout?plan=hot-free&billing=monthly");

    // No duplicate org was created.
    let orgs = hot::db::org::Org::get_orgs_by_user(client.db(), &user_id)
        .await
        .unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0].org_id, org_id);
}

// ---------------------------------------------------------------------------
// Cookie-less fallbacks
// ---------------------------------------------------------------------------

/// Even if the org cookie somehow goes missing on the way to
/// `/billing/create-checkout-form`, the handler must NOT redirect to
/// `/claim-handle` if the user actually has an org. It should fall back to
/// a fresh DB read and route to the org's checkout.
#[tokio::test]
async fn checkout_form_falls_back_to_db_when_cookie_is_missing() {
    let mut client = TestClient::new().await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "alice@example.com",
        Some("Alice"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    hot_app::handlers::create_org(client.db(), &user_id, "Alice", "alice", "individual")
        .await
        .expect("create_org");

    client.login_as(&user_id);

    let resp = client
        .get("/billing/create-checkout-form?plan=hot-free&billing=monthly")
        .await;

    let location = resp.location().unwrap_or("");
    assert!(
        location.starts_with("/@alice/billing/checkout"),
        "checkout_form_handler must route to /@alice/billing/checkout when \
         the user has an org, not bounce to /claim-handle. Got: {}",
        location
    );
}

/// The user is logged in, has no org cookie, and lands on /claim-handle
/// directly. If they *do* have an org, claim_handle_handler must not render
/// the form — it must redirect.
#[tokio::test]
async fn claim_handle_get_falls_back_to_db_when_cookie_is_missing() {
    let mut client = TestClient::new().await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "alice@example.com",
        Some("Alice"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    hot_app::handlers::create_org(client.db(), &user_id, "Alice", "alice", "individual")
        .await
        .expect("create_org");

    client.login_as(&user_id);

    let resp = client
        .get("/claim-handle?plan=hot-free&billing=monthly")
        .await;

    let location = resp.location().unwrap_or("");
    assert!(
        location.starts_with("/@alice/billing/checkout"),
        "claim_handle GET must redirect away when the user already has an org, \
         even if the org cookie isn't set. Got: {}",
        location
    );
}

/// A logged-in user with no org should see the claim-handle form (typical
/// for new OAuth users and freshly-verified email users).
#[tokio::test]
async fn claim_handle_get_renders_form_for_user_without_org() {
    let mut client = TestClient::new().await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "newoauth@example.com",
        Some("New OAuth User"),
        Some(&user_id),
    )
    .await
    .expect("insert user");

    client.login_as(&user_id);

    let resp = client
        .get("/claim-handle?plan=hot-free&billing=monthly")
        .await;

    resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        resp.body.to_lowercase().contains("handle"),
        "should render the claim-handle form for users with no org. \
         Body snippet: {}",
        resp.body.chars().take(300).collect::<String>()
    );
}

#[tokio::test]
async fn oauth_claim_handle_without_plan_redirects_to_plan_selection() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "newoauth@example.com",
        Some("New OAuth User"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    client.login_as(&user_id);

    let form = vec![
        ("account_type", "individual".to_string()),
        ("org_name", String::new()),
        ("org_slug", "new-oauth".to_string()),
    ];
    let resp = client
        .post_form("/claim-handle", &as_form_slice(&form))
        .await;

    resp.assert_redirect_to("/@new-oauth/billing/checkout");
}

#[tokio::test]
async fn hot_cloud_user_without_org_redirects_to_claim_handle() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "newoauth@example.com",
        Some("New OAuth User"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    client.login_as(&user_id);

    let resp = client.get("/").await;

    resp.assert_redirect_to("/claim-handle");
}

#[tokio::test]
async fn hot_cloud_org_without_plan_is_redirected_to_plan_selection() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "alice@example.com",
        Some("Alice"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    hot_app::handlers::create_org(client.db(), &user_id, "Alice", "alice", "individual")
        .await
        .expect("create org");
    client.login_as(&user_id);

    let resp = client.get("/").await;
    resp.assert_redirect_to("/@alice/billing/checkout");
}

#[tokio::test]
async fn non_admin_cannot_create_org_checkout() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;

    let admin_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &admin_id,
        "admin@example.com",
        Some("Admin"),
        Some(&admin_id),
    )
    .await
    .expect("insert admin");
    let org_id =
        hot_app::handlers::create_org(client.db(), &admin_id, "Acme", "acme", "organization")
            .await
            .expect("create org");

    let member_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &member_id,
        "member@example.com",
        Some("Member"),
        Some(&member_id),
    )
    .await
    .expect("insert member");
    hot::db::org::OrgUser::insert_org_user(
        client.db(),
        &Uuid::now_v7(),
        &org_id,
        &member_id,
        None,
        &admin_id,
    )
    .await
    .expect("insert member org_user");

    client.login_as(&member_id);

    client
        .get("/@acme/billing/checkout")
        .await
        .assert_status(axum::http::StatusCode::FORBIDDEN);

    let form = vec![
        ("plan_id", "hot-free".to_string()),
        ("billing_period", "monthly".to_string()),
    ];
    client
        .post_form("/@acme/billing/checkout", &as_form_slice(&form))
        .await
        .assert_status(axum::http::StatusCode::FORBIDDEN);
}

/// Hitting `/@<slug>/billing/checkout` for a slug that doesn't exist must
/// return 404 — handles are claimed explicitly at /claim-handle, never
/// auto-created from URLs.
#[tokio::test]
async fn org_checkout_form_returns_404_when_slug_does_not_exist() {
    let mut client = TestClient::new().await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "stranger@example.com",
        Some("Stranger"),
        Some(&user_id),
    )
    .await
    .expect("insert user");

    client.login_as(&user_id);

    let resp = client
        .get("/@some-other-org/billing/checkout?plan=hot-free&billing=monthly")
        .await;

    resp.assert_status(axum::http::StatusCode::NOT_FOUND);
    assert!(
        hot::db::org::Org::get_org_by_slug(client.db(), "some-other-org")
            .await
            .is_err(),
        "must NOT have auto-created an unrelated slug"
    );
}

// ---------------------------------------------------------------------------
// Sign-up policy (`app.signup`) and self-hosted installs without email
// ---------------------------------------------------------------------------

fn self_host_conf(extra: hot::val::Val) -> hot::val::Val {
    val!({"product": {"experience": "self-host"}}).merge(&extra)
}

fn smtp_conf() -> hot::val::Val {
    val!({"email": {"provider": "smtp", "from": "hot@example.com", "smtp": {"host": "smtp.example.com"}}})
}

async fn assert_signup_needs_invitation(client: &mut TestClient, email: &str) {
    let form = submit_signup(email, client.prime_csrf());
    let resp = client.post_form("/signup", &as_form_slice(&form)).await;
    assert!(
        resp.body.contains("requires an invitation"),
        "uninvited signup must be refused, body = {}",
        resp.body.chars().take(400).collect::<String>()
    );
    let pending = EmailVerification::get_pending_by_email(client.db(), email)
        .await
        .expect("query");
    assert!(pending.is_none(), "no verification email can be sent");
}

#[tokio::test]
async fn self_hosted_signup_without_email_requires_an_invitation() {
    let mut client = TestClient::new_with_conf(self_host_conf(val!({}))).await;
    assert_signup_needs_invitation(&mut client, "alice@example.com").await;
}

#[tokio::test]
async fn self_hosted_signup_with_email_delivery_is_open() {
    let mut client = TestClient::new_with_conf(self_host_conf(smtp_conf())).await;
    let form = submit_signup("alice@example.com", client.prime_csrf());
    let resp = client.post_form("/signup", &as_form_slice(&form)).await;
    resp.assert_status(axum::http::StatusCode::OK);
    let pending = EmailVerification::get_pending_by_email(client.db(), "alice@example.com")
        .await
        .expect("query");
    assert!(pending.is_some(), "open signup sends a verification email");
}

#[tokio::test]
async fn invite_only_signup_admits_only_the_invited_email() {
    let mut client = TestClient::new_with_conf(val!({"app": {"signup": "invite"}})).await;
    assert_signup_needs_invitation(&mut client, "mallory@example.com").await;

    let admin_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &admin_id,
        "admin@example.com",
        Some("Admin"),
        Some(&admin_id),
    )
    .await
    .expect("insert admin");
    let org_id =
        hot_app::handlers::create_org(client.db(), &admin_id, "Acme", "acme", "organization")
            .await
            .expect("create org");
    hot::db::Invite::insert_invite(
        client.db(),
        &Uuid::now_v7(),
        "invite-only-code",
        "bob@example.com",
        &org_id,
        1,
        &admin_id,
        Utc::now() + Duration::days(7),
    )
    .await
    .expect("insert invite");

    // An invitation for someone else does not open sign-up to this email.
    let form = submit_signup("mallory@example.com", client.prime_csrf());
    let resp = client
        .post_form(
            "/signup?invite_code=invite-only-code",
            &as_form_slice(&form),
        )
        .await;
    assert!(
        resp.body.contains("requires an invitation"),
        "{}",
        resp.body
    );

    let form = submit_signup("bob@example.com", client.prime_csrf());
    let resp = client
        .post_form(
            "/signup?invite_code=invite-only-code",
            &as_form_slice(&form),
        )
        .await;
    assert!(
        resp.status.is_redirection(),
        "the invited email signs up, got {}: {}",
        resp.status,
        resp.body.chars().take(300).collect::<String>()
    );
    hot::db::User::get_user_by_email(client.db(), "bob@example.com")
        .await
        .expect("bob has an account");
}

async fn invite_as_admin(
    client: &mut TestClient,
    email: &str,
) -> hot_app::test_support::TestResponse {
    let td = hot::db::insert_test_data(client.db()).await.unwrap();
    let org = hot::db::Org::get_org_uncached(client.db(), &td.org_id)
        .await
        .unwrap();
    client.login_as(&td.user_id);
    client
        .post_form(
            &format!("/@{}/users/invite", org.slug),
            &[("email", email), ("role_id", "1")],
        )
        .await
}

#[tokio::test]
async fn admins_share_invitation_links_when_email_is_unavailable() {
    let mut client = TestClient::new_with_conf(self_host_conf(val!({}))).await;
    let resp = invite_as_admin(&mut client, "carol@example.com").await;
    resp.assert_status(axum::http::StatusCode::OK);
    let invite = hot::db::Invite::get_invites_by_email(client.db(), "carol@example.com")
        .await
        .unwrap()
        .pop()
        .expect("the invitation is stored");
    assert!(
        resp.body
            .contains(&format!("/invite?code={}", invite.invite_code)),
        "the admin sees the invitation link, body = {}",
        resp.body.chars().take(400).collect::<String>()
    );
}

#[tokio::test]
async fn invitations_are_emailed_when_email_is_configured() {
    let mut client = TestClient::new_with_conf(self_host_conf(smtp_conf())).await;
    let resp = invite_as_admin(&mut client, "dave@example.com").await;
    assert!(
        resp.status.is_redirection(),
        "{}: {}",
        resp.status,
        resp.body
    );

    // The worker sends what the outbox holds, so the invitation must be there.
    let invite = hot::db::Invite::get_invites_by_email(client.db(), "dave@example.com")
        .await
        .unwrap()
        .pop()
        .expect("the invitation is stored");
    let DatabasePool::Sqlite(pool) = client.db().as_ref() else {
        panic!("these tests use SQLite");
    };
    let (from_address, text_body): (String, Option<String>) =
        sqlx::query_as("SELECT from_address, text_body FROM email_queue WHERE to_address = ?")
            .bind("dave@example.com")
            .fetch_optional(pool)
            .await
            .unwrap()
            .expect("the invitation email is queued");
    assert!(from_address.contains("hot@example.com"), "{from_address}");
    let link = format!("/invite?code={}", invite.invite_code);
    assert!(
        text_body
            .as_deref()
            .is_some_and(|text| text.contains(&link)),
        "the email carries the invitation link, got {text_body:?}"
    );
}

// ---------------------------------------------------------------------------
// Billing lifecycle & plan selection hardening
// ---------------------------------------------------------------------------

async fn seed_test_plans(db: &DatabasePool) -> (Uuid, Uuid) {
    let DatabasePool::Sqlite(pool) = db else {
        panic!("these tests use SQLite");
    };
    let free_uuid = Uuid::now_v7();
    let pro_uuid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO plan (plan_uuid, plan_id, plan_name, base_price_monthly_cents, base_price_annual_cents, sort_order, active, features)
         VALUES (?, 'hot-free', 'Free', 0, 0, 1, 1, '{\"runs_per_month\":1000,\"storage_bytes\":104857600,\"team_members\":1}')",
    )
    .bind(free_uuid)
    .execute(pool)
    .await
    .expect("seed free plan");
    sqlx::query(
        "INSERT INTO plan (plan_uuid, plan_id, plan_name, base_price_monthly_cents, base_price_annual_cents, sort_order, active, features)
         VALUES (?, 'hot-cloud-pro', 'Pro', 10000, 100000, 2, 1, '{\"runs_per_month\":1000000,\"storage_bytes\":107374182400,\"team_members\":20}')",
    )
    .bind(pro_uuid)
    .execute(pool)
    .await
    .expect("seed pro plan");
    (free_uuid, pro_uuid)
}

#[tokio::test]
async fn hot_cloud_org_with_pending_plan_is_redirected_to_plan_selection() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;
    let (_free_uuid, pro_uuid) = seed_test_plans(client.db()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "pending@example.com",
        Some("Pending"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    let org_id = hot_app::handlers::create_org(
        client.db(),
        &user_id,
        "Pending Org",
        "pending-org",
        "individual",
    )
    .await
    .expect("create org");
    hot::db::OrgPlan::create(
        client.db(),
        &org_id,
        &pro_uuid,
        hot::db::BillingPeriod::Monthly,
        &user_id,
    )
    .await
    .expect("create pending org_plan");

    client.login_as(&user_id);

    let resp = client.get("/").await;
    resp.assert_redirect_to("/@pending-org/billing/checkout");
}

#[tokio::test]
async fn billing_cancel_and_reactivate_reject_pending_and_inactive_plans() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;
    let (_free_uuid, pro_uuid) = seed_test_plans(client.db()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "billing-guard@example.com",
        Some("Guard"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    let org_id = hot_app::handlers::create_org(
        client.db(),
        &user_id,
        "Guard Org",
        "guard-org",
        "organization",
    )
    .await
    .expect("create org");
    let org_plan = hot::db::OrgPlan::create(
        client.db(),
        &org_id,
        &pro_uuid,
        hot::db::BillingPeriod::Monthly,
        &user_id,
    )
    .await
    .expect("create pending org_plan");

    client.login_as(&user_id);

    // Pending plan cannot be reactivated or cancelled.
    client
        .post_form("/@guard-org/billing/reactivate", &[])
        .await
        .assert_status(axum::http::StatusCode::BAD_REQUEST);
    client
        .post_form("/@guard-org/billing/cancel", &[])
        .await
        .assert_status(axum::http::StatusCode::BAD_REQUEST);

    let still_pending = hot::db::OrgPlan::get_by_id(client.db(), &org_plan.org_plan_id)
        .await
        .expect("reload org_plan");
    assert_eq!(
        still_pending.status(),
        Some(hot::db::OrgPlanStatus::Pending),
        "reactivate must never activate a pending plan"
    );

    // Inactive plan cannot be reactivated either.
    hot::db::OrgPlan::cancel_immediately(client.db(), &org_plan.org_plan_id, &user_id)
        .await
        .expect("mark inactive");
    client
        .post_form("/@guard-org/billing/reactivate", &[])
        .await
        .assert_status(axum::http::StatusCode::BAD_REQUEST);

    let still_inactive = hot::db::OrgPlan::get_by_id(client.db(), &org_plan.org_plan_id)
        .await
        .expect("reload org_plan");
    assert_eq!(
        still_inactive.status(),
        Some(hot::db::OrgPlanStatus::Inactive),
        "reactivate must never activate an inactive plan"
    );
}

#[tokio::test]
async fn org_billing_template_displays_annual_price_and_cancel_reactivate_states() {
    use askama::Template;

    let client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;
    let (_free_uuid, pro_uuid) = seed_test_plans(client.db()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "annual@example.com",
        Some("Annual"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    let org_id = hot_app::handlers::create_org(
        client.db(),
        &user_id,
        "Annual Org",
        "annual-org",
        "organization",
    )
    .await
    .expect("create org");
    let org = hot::db::Org::get_org_uncached(client.db(), &org_id)
        .await
        .expect("load org");
    let plan = hot::db::Plan::get_by_id(client.db(), &pro_uuid)
        .await
        .expect("load plan");
    let org_plan = hot::db::OrgPlan::create(
        client.db(),
        &org_id,
        &pro_uuid,
        hot::db::BillingPeriod::Annual,
        &user_id,
    )
    .await
    .expect("create org_plan");
    let user = hot::db::User::get_user(client.db(), &user_id)
        .await
        .expect("load user");
    let session = hot_app::auth::Session {
        user,
        user_initials: "AN".to_string(),
        user_name: "Annual".to_string(),
        current_org: Some(org.clone()),
        user_orgs: vec![org.clone()],
        is_current_org_admin: true,
        current_env: None,
        current_org_envs: vec![],
        display_timezone: "UTC".to_string(),
        timezone_abbreviation: "UTC".to_string(),
        current_org_subscription_status: Some(hot::db::OrgPlanStatus::Active),
        current_org_plan_name: Some(plan.plan_name.clone()),
        current_org_features: hot::db::Features::empty(),
        value_format: "hot".to_string(),
        product_experience: hot::product::ProductExperienceMode::HotCloud,
        billing_enabled: true,
        product_web_url: "https://hot.dev".to_string(),
        product_pricing_url: "https://hot.dev/pricing".to_string(),
        product_support_email: "support@hot.dev".to_string(),
        api_url: "https://api.hot.dev".to_string(),
        current_org_hold: None,
    };

    // Pending annual plan: shows $1000/year and no Cancel button.
    let pending_html = hot_app::templates::OrgBilling {
        title: "Billing",
        page_context: hot_app::templates::PrivatePageContext::new("billing", &session),
        org: &org,
        subscription: Some(org_plan.clone()),
        plan: Some(plan.clone()),
        success_message: "",
        error_message: "",
        billing_provider_configured: true,
        cancel_at_period_end: false,
        has_provider_subscription: false,
    }
    .render()
    .expect("render pending org_billing");
    assert!(
        pending_html.contains("$1000/year"),
        "pending annual must display $1000/year"
    );
    assert!(
        !pending_html.contains("onclick=\"showCancelModal()\""),
        "pending subscription must not show Cancel Subscription trigger"
    );

    // Active annual plan with provider subscription: shows $1000/year and Cancel trigger.
    let now = Utc::now();
    hot::db::OrgPlan::update_after_checkout(
        client.db(),
        &org_plan.org_plan_id,
        &pro_uuid,
        "annual",
        now,
        now + Duration::days(365),
        &user_id,
    )
    .await
    .expect("activate annual plan");
    let active_plan = hot::db::OrgPlan::get_by_id(client.db(), &org_plan.org_plan_id)
        .await
        .expect("reload active org_plan");

    let active_html = hot_app::templates::OrgBilling {
        title: "Billing",
        page_context: hot_app::templates::PrivatePageContext::new("billing", &session),
        org: &org,
        subscription: Some(active_plan.clone()),
        plan: Some(plan.clone()),
        success_message: "",
        error_message: "",
        billing_provider_configured: true,
        cancel_at_period_end: false,
        has_provider_subscription: true,
    }
    .render()
    .expect("render active org_billing");
    assert!(active_html.contains("$1000/year"));
    assert!(active_html.contains("onclick=\"showCancelModal()\""));

    // Scheduled cancellation: shows Cancelling badge and Reactivate button instead of Cancel.
    let cancelling_html = hot_app::templates::OrgBilling {
        title: "Billing",
        page_context: hot_app::templates::PrivatePageContext::new("billing", &session),
        org: &org,
        subscription: Some(active_plan),
        plan: Some(plan),
        success_message: "",
        error_message: "",
        billing_provider_configured: true,
        cancel_at_period_end: true,
        has_provider_subscription: true,
    }
    .render()
    .expect("render cancelling org_billing");
    assert!(cancelling_html.contains("Cancelling"));
    assert!(cancelling_html.contains("Reactivate Subscription"));
    assert!(!cancelling_html.contains("onclick=\"showCancelModal()\""));
}

#[tokio::test]
async fn org_plan_select_allows_period_switch_and_pending_reselection() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;
    let (_free_uuid, pro_uuid) = seed_test_plans(client.db()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "switcher@example.com",
        Some("Switcher"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    let org_id = hot_app::handlers::create_org(
        client.db(),
        &user_id,
        "Switch Org",
        "switch-org",
        "organization",
    )
    .await
    .expect("create org");
    let org_plan = hot::db::OrgPlan::create(
        client.db(),
        &org_id,
        &pro_uuid,
        hot::db::BillingPeriod::Monthly,
        &user_id,
    )
    .await
    .expect("create pending org_plan");

    client.login_as(&user_id);

    // While Pending on Pro, the Pro tier must still be selectable (not locked as Current Plan).
    let pending_page = client.get("/@switch-org/billing/checkout").await;
    pending_page.assert_status(axum::http::StatusCode::OK);
    assert!(
        !pending_page.body.contains("data-is-current-plan=\"true\""),
        "pending org_plan should not lock current tier as active"
    );

    // Once Active on Pro monthly, the page marks Pro as the current plan with monthly period,
    // allowing JS to switch to Annual.
    let now = Utc::now();
    hot::db::OrgPlan::update_after_checkout(
        client.db(),
        &org_plan.org_plan_id,
        &pro_uuid,
        "monthly",
        now,
        now + Duration::days(30),
        &user_id,
    )
    .await
    .expect("activate org_plan");

    let active_page = client.get("/@switch-org/billing/checkout").await;
    active_page.assert_status(axum::http::StatusCode::OK);
    assert!(
        active_page.body.contains("data-is-current-plan=\"true\""),
        "active org_plan should mark current tier"
    );
    assert!(
        active_page.body.contains("Switch to Annual"),
        "plan selector should include billing-period switch label"
    );
}

#[tokio::test]
async fn new_org_post_rejects_invalid_plan_and_billing_before_creating_org() {
    let mut client = TestClient::new_with_conf(hot_cloud_billing_conf()).await;
    let (free_uuid, _pro_uuid) = seed_test_plans(client.db()).await;

    let user_id = Uuid::now_v7();
    hot::db::User::insert_user(
        client.db(),
        &user_id,
        "creator@example.com",
        Some("Creator"),
        Some(&user_id),
    )
    .await
    .expect("insert user");
    // Give the user an existing active org so onboarding middleware allows /orgs/new.
    let existing_org_id = hot_app::handlers::create_org(
        client.db(),
        &user_id,
        "Primary Org",
        "primary-org",
        "organization",
    )
    .await
    .expect("create existing org");
    let existing_plan = hot::db::OrgPlan::create(
        client.db(),
        &existing_org_id,
        &free_uuid,
        hot::db::BillingPeriod::Monthly,
        &user_id,
    )
    .await
    .expect("create existing org_plan");
    hot::db::OrgPlan::activate_free(client.db(), &existing_plan.org_plan_id)
        .await
        .expect("activate existing org_plan");

    client.login_as(&user_id);

    let post_url = format!("/orgs/new?org_id={}", existing_org_id);

    // Invalid plan_id must be rejected without creating the org.
    let bad_plan_resp = client
        .post_form(
            &post_url,
            &[
                ("org_name", "Ghost Org"),
                ("org_slug", "ghost-org"),
                ("plan_id", "nonexistent-plan"),
                ("billing_period", "monthly"),
            ],
        )
        .await;
    bad_plan_resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        bad_plan_resp.body.contains("Please select a valid plan"),
        "expected invalid plan error, got snippet: {}",
        bad_plan_resp.body.chars().take(500).collect::<String>()
    );
    assert!(
        hot::db::org::Org::get_org_by_slug(client.db(), "ghost-org")
            .await
            .is_err(),
        "invalid plan must not create an orphan org"
    );

    // Invalid billing_period must also be rejected without creating the org.
    let bad_period_resp = client
        .post_form(
            &post_url,
            &[
                ("org_name", "Ghost Org 2"),
                ("org_slug", "ghost-org-2"),
                ("plan_id", "hot-free"),
                ("billing_period", "weekly"),
            ],
        )
        .await;
    bad_period_resp.assert_status(axum::http::StatusCode::OK);
    assert!(
        bad_period_resp.body.contains("Invalid billing period"),
        "expected invalid billing period error, got snippet: {}",
        bad_period_resp.body.chars().take(500).collect::<String>()
    );
    assert!(
        hot::db::org::Org::get_org_by_slug(client.db(), "ghost-org-2")
            .await
            .is_err(),
        "invalid billing period must not create an orphan org"
    );
}
