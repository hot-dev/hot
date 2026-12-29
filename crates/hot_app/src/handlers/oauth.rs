use crate::auth::{generate_token, jwt_cookie_name};
use crate::handlers::{add_presence_cookie, process_invite_code};
use crate::oauth::{
    OAuthConfig, create_github_client, create_google_client, exchange_code_for_token,
    fetch_github_user_info, fetch_google_user_info, get_github_auth_url, get_google_auth_url,
};
use crate::templates;
use askama::Template;
use axum::extract::Extension;
use axum::extract::{Query, State};
use axum::response::{Html, Redirect};
use axum_extra::extract::CookieJar;
use hot::db::{DatabasePool, User, UserAuth};
use hot::val::Val;
use oauth2::AuthorizationCode;
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

const OAUTH_STATE_COOKIE_NAME: &str = "hot_oauth_state";
const OAUTH_INVITE_COOKIE_NAME: &str = "hot_oauth_invite";
const OAUTH_NEXT_COOKIE_NAME: &str = "hot_oauth_next";
const OAUTH_PLAN_COOKIE_NAME: &str = "hot_oauth_plan";
const OAUTH_BILLING_COOKIE_NAME: &str = "hot_oauth_billing";
const OAUTH_PENDING_COOKIE_NAME: &str = "hot_oauth_pending";

/// Query parameters for OAuth initiation
#[derive(Deserialize, Debug)]
pub struct OAuthInitQuery {
    pub invite_code: Option<String>,
    pub next: Option<String>,
    pub plan: Option<String>,
    pub billing: Option<String>,
}

/// Query parameters for OAuth callback
#[derive(Deserialize, Debug)]
pub struct OAuthCallbackQuery {
    pub code: String,
    pub state: String,
}

/// Log a configuration failure; the browser only learns sign-in is unavailable.
fn oauth_config_error(error: String) -> Html<String> {
    tracing::error!("hot.dev: APP OAuth configuration failed: {error}");
    Html("Sign-in with this provider is unavailable. Please contact support.".to_string())
}

/// Google OAuth initiation handler
pub async fn google_auth_handler(
    Query(params): Query<OAuthInitQuery>,
    cookies: CookieJar,
) -> Result<(CookieJar, Redirect), Html<String>> {
    let config = OAuthConfig::from_env().map_err(oauth_config_error)?;

    let google_config = match config.google {
        Some(cfg) => cfg,
        None => {
            return Err(Html(
                "Google OAuth is not configured. Please contact support.".to_string(),
            ));
        }
    };

    let redirect_url = format!("{}/auth/google/callback", config.redirect_base_url);

    let client = create_google_client(&google_config, &redirect_url).map_err(|e| {
        tracing::error!("Failed to create Google OAuth client: {}", e);
        Html("Failed to initialize Google OAuth".to_string())
    })?;

    let (auth_url, csrf_token) = get_google_auth_url(&client, params.invite_code.as_deref())
        .map_err(|e| {
            tracing::error!("Failed to generate Google auth URL: {}", e);
            Html("Failed to generate Google authorization URL".to_string())
        })?;

    // Store CSRF token in secure cookie
    let mut updated_cookies = cookies.add(crate::auth::build_cookie(
        OAUTH_STATE_COOKIE_NAME,
        csrf_token.secret().clone(),
        time::Duration::minutes(10),
    ));

    // Store invite code in cookie if provided
    if let Some(invite_code) = params.invite_code {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_INVITE_COOKIE_NAME,
            invite_code,
            time::Duration::minutes(10),
        ));
    }

    // Store next URL in cookie if provided (for post-login redirect)
    if let Some(next) = params.next.filter(|n| crate::auth::is_safe_next(n)) {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_NEXT_COOKIE_NAME,
            next,
            time::Duration::minutes(10),
        ));
    }

    // Store plan and billing in cookies if provided (for post-signup plan flow)
    if let Some(plan) = params.plan.filter(|p| !p.is_empty()) {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_PLAN_COOKIE_NAME,
            plan,
            time::Duration::minutes(10),
        ));
    }

    if let Some(billing) = params.billing.filter(|b| !b.is_empty()) {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_BILLING_COOKIE_NAME,
            billing,
            time::Duration::minutes(10),
        ));
    }

    Ok((updated_cookies, Redirect::to(auth_url.as_str())))
}

/// Google OAuth callback handler
pub async fn google_callback_handler(
    Query(params): Query<OAuthCallbackQuery>,
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    cookies: CookieJar,
) -> Result<(CookieJar, Redirect), Html<String>> {
    // Verify CSRF state token
    let stored_state = cookies
        .get(OAUTH_STATE_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .ok_or_else(|| Html("Invalid OAuth state (missing cookie)".to_string()))?;

    if stored_state != params.state {
        tracing::warn!("OAuth state mismatch");
        return Err(Html("Invalid OAuth state (mismatch)".to_string()));
    }

    if let Err(retry_after) = crate::rate_limit::check_oauth_callback_global(&conf, "google") {
        tracing::warn!(provider = "google", "OAuth callback global backstop hit");
        return Err(Html(format!(
            "We're receiving an unusually high volume of sign-ins right now. Please try again in {} minutes.",
            retry_after.div_ceil(60).max(1)
        )));
    }

    let config = OAuthConfig::from_env().map_err(oauth_config_error)?;
    let google_config = config
        .google
        .ok_or_else(|| Html("Google OAuth is not configured".to_string()))?;

    let redirect_url = format!("{}/auth/google/callback", config.redirect_base_url);
    let client = create_google_client(&google_config, &redirect_url)
        .map_err(|e| Html(super::logged_failure("Failed to create OAuth client", e)))?;

    // Exchange authorization code for access token
    let access_token = exchange_code_for_token(&client, AuthorizationCode::new(params.code))
        .await
        .map_err(|e| {
            tracing::error!("Failed to exchange code for token: {}", e);
            Html("Failed to authenticate with Google".to_string())
        })?;

    // Fetch user info from Google
    let user_info = fetch_google_user_info(&access_token).await.map_err(|e| {
        tracing::error!("Failed to fetch Google user info: {}", e);
        Html("Failed to fetch user information from Google".to_string())
    })?;

    // Verify email is verified
    if !user_info.verified_email {
        return Err(Html(
            "Your Google email is not verified. Please verify your email and try again."
                .to_string(),
        ));
    }

    // Handle user creation or login
    let signin = handle_oauth_user(
        &db,
        &conf,
        &user_info.email,
        "google",
        &user_info.id,
        user_info.name.as_deref(),
        invite_cookie(&cookies).as_deref(),
    )
    .await
    .map_err(|e| Html(format!("Authentication failed: {}", e)))?;

    complete_oauth_signin(&db, &conf, cookies, signin).await
}

/// The invite code carried from the OAuth initiation, if any.
fn invite_cookie(cookies: &CookieJar) -> Option<String> {
    cookies
        .get(OAUTH_INVITE_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .filter(|code| !code.is_empty())
}

/// Finish an OAuth sign-in once a user record has been resolved: process the
/// invite cookie, set the session cookies, clear the OAuth cookies, and
/// compute the redirect. Shared by the Google/GitHub callbacks and the
/// GitHub email-selection POST.
async fn complete_oauth_signin(
    db: &DatabasePool,
    conf: &Val,
    cookies: CookieJar,
    signin: OAuthSignin,
) -> Result<(CookieJar, Redirect), Html<String>> {
    let OAuthSignin {
        user,
        is_new_user,
        admitted_by,
    } = signin;
    // The invitation that admitted a new account, else the invite cookie's.
    let invite_code = admitted_by.or_else(|| invite_cookie(&cookies));

    // Process invite code if provided. On failure, complete the sign-in but
    // land on the invite page, which explains why it could not be applied.
    let mut invite_error_redirect: Option<String> = None;
    if let Some(invite_code) = invite_code.as_ref()
        && !invite_code.is_empty()
        && let Err(e) = process_invite_code(db, &user.user_id, invite_code).await
    {
        tracing::warn!("Invite processing failed during OAuth signin: {}", e);
        invite_error_redirect = Some(format!("/invite?code={}", invite_code));
    }

    // Generate JWT token
    let token = generate_token(&user.user_id, conf).map_err(|e| {
        Html(super::logged_failure(
            "Failed to generate authentication token",
            e,
        ))
    })?;

    // Set JWT cookie
    let jwt_cookie = crate::auth::build_cookie(
        jwt_cookie_name(),
        token,
        time::Duration::days(crate::auth::SESSION_COOKIE_DAYS),
    );

    // Read cookies before clearing
    let next_url = cookies
        .get(OAUTH_NEXT_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .filter(|n| crate::auth::is_safe_next(n));

    let oauth_plan = cookies
        .get(OAUTH_PLAN_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .filter(|p| !p.is_empty());

    let oauth_billing = cookies
        .get(OAUTH_BILLING_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .filter(|b| !b.is_empty());

    // Clear all OAuth cookies
    let updated_cookies = clear_oauth_cookies(cookies.add(jwt_cookie));

    // Add cross-subdomain presence cookie
    let final_cookies = add_presence_cookie(updated_cookies);

    // Determine redirect: invite problems take priority, then new users go
    // to claim-handle, existing users go to dashboard/plan
    let redirect_to = match invite_error_redirect {
        Some(target) => target,
        None => {
            determine_oauth_redirect(
                next_url.as_deref(),
                oauth_plan.as_deref(),
                oauth_billing.as_deref(),
                is_new_user,
                db,
                &user,
            )
            .await
        }
    };

    Ok((final_cookies, Redirect::to(&redirect_to)))
}

/// GitHub OAuth initiation handler
pub async fn github_auth_handler(
    Query(params): Query<OAuthInitQuery>,
    cookies: CookieJar,
) -> Result<(CookieJar, Redirect), Html<String>> {
    let config = OAuthConfig::from_env().map_err(oauth_config_error)?;

    let github_config = match config.github {
        Some(cfg) => cfg,
        None => {
            return Err(Html(
                "GitHub OAuth is not configured. Please contact support.".to_string(),
            ));
        }
    };

    let redirect_url = format!("{}/auth/github/callback", config.redirect_base_url);

    let client = create_github_client(&github_config, &redirect_url).map_err(|e| {
        tracing::error!("Failed to create GitHub OAuth client: {}", e);
        Html("Failed to initialize GitHub OAuth".to_string())
    })?;

    let (auth_url, csrf_token) = get_github_auth_url(&client, params.invite_code.as_deref())
        .map_err(|e| {
            tracing::error!("Failed to generate GitHub auth URL: {}", e);
            Html("Failed to generate GitHub authorization URL".to_string())
        })?;

    // Store CSRF token in secure cookie
    let mut updated_cookies = cookies.add(crate::auth::build_cookie(
        OAUTH_STATE_COOKIE_NAME,
        csrf_token.secret().clone(),
        time::Duration::minutes(10),
    ));

    // Store invite code in cookie if provided
    if let Some(invite_code) = params.invite_code {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_INVITE_COOKIE_NAME,
            invite_code,
            time::Duration::minutes(10),
        ));
    }

    // Store next URL in cookie if provided (for post-login redirect)
    if let Some(next) = params.next.filter(|n| crate::auth::is_safe_next(n)) {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_NEXT_COOKIE_NAME,
            next,
            time::Duration::minutes(10),
        ));
    }

    // Store plan and billing in cookies if provided (for post-signup plan flow)
    if let Some(plan) = params.plan.filter(|p| !p.is_empty()) {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_PLAN_COOKIE_NAME,
            plan,
            time::Duration::minutes(10),
        ));
    }

    if let Some(billing) = params.billing.filter(|b| !b.is_empty()) {
        updated_cookies = updated_cookies.add(crate::auth::build_cookie(
            OAUTH_BILLING_COOKIE_NAME,
            billing,
            time::Duration::minutes(10),
        ));
    }

    Ok((updated_cookies, Redirect::to(auth_url.as_str())))
}

/// GitHub OAuth callback handler
pub async fn github_callback_handler(
    Query(params): Query<OAuthCallbackQuery>,
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    cookies: CookieJar,
) -> Result<(CookieJar, Redirect), Html<String>> {
    // Verify CSRF state token
    let stored_state = cookies
        .get(OAUTH_STATE_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .ok_or_else(|| Html("Invalid OAuth state (missing cookie)".to_string()))?;

    if stored_state != params.state {
        tracing::warn!("OAuth state mismatch");
        return Err(Html("Invalid OAuth state (mismatch)".to_string()));
    }

    if let Err(retry_after) = crate::rate_limit::check_oauth_callback_global(&conf, "github") {
        tracing::warn!(provider = "github", "OAuth callback global backstop hit");
        return Err(Html(format!(
            "We're receiving an unusually high volume of sign-ins right now. Please try again in {} minutes.",
            retry_after.div_ceil(60).max(1)
        )));
    }

    let config = OAuthConfig::from_env().map_err(oauth_config_error)?;
    let github_config = config
        .github
        .ok_or_else(|| Html("GitHub OAuth is not configured".to_string()))?;

    let redirect_url = format!("{}/auth/github/callback", config.redirect_base_url);
    let client = create_github_client(&github_config, &redirect_url)
        .map_err(|e| Html(super::logged_failure("Failed to create OAuth client", e)))?;

    // Exchange authorization code for access token
    let access_token = exchange_code_for_token(&client, AuthorizationCode::new(params.code))
        .await
        .map_err(|e| {
            tracing::error!("Failed to exchange code for token: {}", e);
            Html("Failed to authenticate with GitHub".to_string())
        })?;

    // Fetch user info from GitHub
    let user_info = fetch_github_user_info(&access_token).await.map_err(|e| {
        tracing::error!("Failed to fetch GitHub user info: {}", e);
        Html("Failed to fetch user information from GitHub".to_string())
    })?;

    // Require a VERIFIED email from GitHub (resolved via /user/emails)
    let primary_email = user_info.email.clone().ok_or_else(|| {
        Html(
            "Your GitHub account has no verified email address. Please verify an email on GitHub and try again."
                .to_string(),
        )
    })?;
    let provider_user_id = user_info.id.to_string();

    // Decide which verified email to use for this GitHub identity:
    //  1. Identity already linked → email is irrelevant, log straight in.
    //  2. Invite email matches one of the verified emails → use it (the
    //     invite delivery proved the user wants that address here).
    //  3. Multiple verified emails, none disambiguated → ask the user.
    //  4. Otherwise → primary verified email.
    let identity_linked = UserAuth::get_by_provider_user_id(&db, "github", &provider_user_id)
        .await
        .is_ok();

    let invite_email = match cookies
        .get(OAUTH_INVITE_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .filter(|c| !c.is_empty())
    {
        Some(code) => hot::db::invite::Invite::get_invite_by_code(&db, &code)
            .await
            .ok()
            .map(|invite| invite.email),
        None => None,
    };

    let email = if identity_linked {
        primary_email
    } else if let Some(matched) =
        resolve_invite_email(invite_email.as_deref(), &user_info.verified_emails)
    {
        tracing::debug!("GitHub OAuth email resolved via invite match: {}", matched);
        matched
    } else if user_info.verified_emails.len() > 1 {
        // Ambiguous: let the user pick. Stash the OAuth result in a signed,
        // short-lived cookie so the selection POST can finish the sign-in
        // without re-running the provider flow. The other OAuth cookies
        // (invite/plan/billing/next) stay in place until completion.
        let pending = PendingEmailSelection {
            provider: "github".to_string(),
            provider_user_id,
            name: user_info.name.clone(),
            emails: user_info.verified_emails.clone(),
            exp: (chrono::Utc::now() + chrono::Duration::minutes(10)).timestamp() as usize,
        };
        let state = encode_pending_selection(&pending).map_err(|e| {
            Html(super::logged_failure(
                "Failed to prepare email selection",
                e,
            ))
        })?;
        let updated_cookies = cookies.add(crate::auth::build_cookie(
            OAUTH_PENDING_COOKIE_NAME,
            state,
            time::Duration::minutes(10),
        ));
        return Ok((updated_cookies, Redirect::to("/auth/github/select-email")));
    } else {
        primary_email
    };

    // Handle user creation or login
    let signin = handle_oauth_user(
        &db,
        &conf,
        &email,
        "github",
        &user_info.id.to_string(),
        user_info.name.as_deref(),
        invite_cookie(&cookies).as_deref(),
    )
    .await
    .map_err(|e| Html(format!("Authentication failed: {}", e)))?;

    complete_oauth_signin(&db, &conf, cookies, signin).await
}

/// If an invite is in play and its email is among the user's verified
/// provider emails, that's the email to use — case-insensitive match,
/// returning the provider's casing.
fn resolve_invite_email(invite_email: Option<&str>, verified: &[String]) -> Option<String> {
    let invite_email = invite_email?;
    verified
        .iter()
        .find(|e| e.eq_ignore_ascii_case(invite_email))
        .cloned()
}

/// Signed, short-lived state carried between the GitHub callback and the
/// email-selection POST. The JWT signature prevents tampering with the email
/// list; `exp` bounds the window.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PendingEmailSelection {
    provider: String,
    provider_user_id: String,
    name: Option<String>,
    emails: Vec<String>,
    exp: usize,
}

fn encode_pending_selection(pending: &PendingEmailSelection) -> Result<String, String> {
    let secret = crate::auth::get_session_secret()?;
    let key = jsonwebtoken::EncodingKey::from_secret(secret.as_ref())
        .map_err(|e| format!("Failed to encode pending selection: {}", e))?;
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        pending,
        &key,
    )
    .map_err(|e| format!("Failed to encode pending selection: {}", e))
}

fn decode_pending_selection(token: &str) -> Result<PendingEmailSelection, String> {
    let secret = crate::auth::get_session_secret()?;
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.set_required_spec_claims(&["exp"]);
    let key = jsonwebtoken::DecodingKey::from_secret(secret.as_ref())
        .map_err(|e| format!("Invalid or expired email selection session: {}", e))?;
    jsonwebtoken::decode::<PendingEmailSelection>(token, &key, &validation)
        .map(|data| data.claims)
        .map_err(|e| format!("Invalid or expired email selection session: {}", e))
}

/// GET /auth/github/select-email — show the verified-email picker for a
/// pending GitHub sign-in.
pub async fn github_select_email_handler(cookies: CookieJar) -> Result<Html<String>, Redirect> {
    let Some(state) = cookies.get(OAUTH_PENDING_COOKIE_NAME).map(|c| c.value()) else {
        // No pending selection (expired, or direct navigation) — restart.
        return Err(Redirect::to("/signin"));
    };
    let pending = decode_pending_selection(state).map_err(|_| Redirect::to("/signin"))?;

    let template = templates::OAuthSelectEmail {
        title: "Choose Your Email",
        page_context: templates::PublicPageContext::new("signin"),
        emails: &pending.emails,
    };
    Ok(Html(template.render().unwrap()))
}

/// Form body for the email-selection POST.
#[derive(Deserialize, Debug)]
pub struct SelectEmailForm {
    pub email: String,
}

/// POST /auth/github/select-email — complete a pending GitHub sign-in with
/// the chosen verified email.
pub async fn github_select_email_post_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    cookies: CookieJar,
    axum::extract::Form(form): axum::extract::Form<SelectEmailForm>,
) -> Result<(CookieJar, Redirect), Html<String>> {
    let state = cookies
        .get(OAUTH_PENDING_COOKIE_NAME)
        .map(|c| c.value().to_string())
        .ok_or_else(|| Html("Your sign-in session expired. Please sign in again.".to_string()))?;
    let pending = decode_pending_selection(&state).map_err(Html)?;

    // The chosen email must be one of the verified emails captured at
    // callback time — the signed state is the source of truth.
    let email = pending
        .emails
        .iter()
        .find(|e| e.eq_ignore_ascii_case(form.email.trim()))
        .cloned()
        .ok_or_else(|| Html("Please choose one of your verified GitHub emails.".to_string()))?;

    let signin = handle_oauth_user(
        &db,
        &conf,
        &email,
        &pending.provider,
        &pending.provider_user_id,
        pending.name.as_deref(),
        invite_cookie(&cookies).as_deref(),
    )
    .await
    .map_err(|e| Html(format!("Authentication failed: {}", e)))?;

    complete_oauth_signin(&db, &conf, cookies, signin).await
}

/// The account an OAuth sign-in resolved to.
pub struct OAuthSignin {
    pub user: User,
    pub is_new_user: bool,
    /// Under invite-only sign-up, the invitation that admitted a new account.
    pub admitted_by: Option<String>,
}

/// Handle OAuth user creation or login. `invite_code` is the invitation the
/// sign-in started from, if any.
pub async fn handle_oauth_user(
    db: &DatabasePool,
    conf: &Val,
    email: &str,
    provider: &str, // "google" or "github"
    provider_user_id: &str,
    name: Option<&str>,
    invite_code: Option<&str>,
) -> Result<OAuthSignin, String> {
    let existing = |user: User| OAuthSignin {
        user,
        is_new_user: false,
        admitted_by: None,
    };
    // Resolution order:
    //   1. provider_user_id — the stable key. Survives the user changing
    //      their email at the provider and changes to our email-resolution
    //      policy (e.g. verified-primary vs public-profile email).
    //   2. email match — links the provider to an existing account
    //      (first OAuth login for an email/password user).
    //   3. create a new user.
    if let Ok(auth) = UserAuth::get_by_provider_user_id(db, provider, provider_user_id).await {
        let user = User::get_user(db, &auth.user_id)
            .await
            .map_err(|e| super::logged_failure("Failed to load user for OAuth login", e))?;
        if !user.active {
            return Err("Your account has been deactivated.".to_string());
        }
        tracing::debug!(
            "User {} logged in with {} (matched by provider_user_id)",
            user.email,
            provider
        );
        return Ok(existing(user));
    }

    // Check if user already exists with this email
    match User::get_user_by_email(db, email).await {
        Ok(user) => {
            if !user.active {
                return Err("Your account has been deactivated.".to_string());
            }
            // User exists, check if they have this OAuth provider linked
            match UserAuth::get_user_auth(db, &user.user_id, provider).await {
                Ok(existing_auth) => {
                    if let Some(stored_id) = existing_auth
                        .auth_data
                        .as_ref()
                        .and_then(|data| data.get("provider_user_id"))
                        .and_then(|value| value.as_str())
                        && stored_id != provider_user_id
                    {
                        tracing::warn!(
                            provider,
                            user_id = %user.user_id,
                            "Rejected OAuth login: email matches account linked to a different provider_user_id"
                        );
                        return Err(
                            "This email is already linked to a different account with this provider."
                                .to_string(),
                        );
                    }
                    // OAuth already linked, just log them in
                    tracing::debug!("User {} logged in with {}", email, provider);
                    Ok(existing(user))
                }
                Err(_) => {
                    // User exists but doesn't have this OAuth provider linked
                    // Link this OAuth provider to the existing account
                    let user_auth_id = Uuid::now_v7();
                    let auth_data = serde_json::json!({
                        "provider_user_id": provider_user_id,
                    });

                    UserAuth::insert_user_auth(
                        db,
                        &user_auth_id,
                        &user.user_id,
                        provider,
                        email,
                        Some(&auth_data),
                        &user.user_id,
                    )
                    .await
                    .map_err(|e| super::logged_failure("Failed to link OAuth provider", e))?;

                    tracing::debug!("Linked {} OAuth to existing user {}", provider, email);
                    Ok(existing(user))
                }
            }
        }
        Err(_) => {
            // User doesn't exist, create new user with OAuth. Under
            // invite-only sign-up, an invitation that can be applied admits
            // the account, and is applied once it exists.
            let admitted_by = if crate::signup::verified_signup_open(conf) {
                None
            } else {
                match crate::signup::admitting_invite(db, email, invite_code).await? {
                    Some(invite) => Some(invite.invite_code),
                    None => {
                        return Err(
                            "Signing up requires an invitation sent to this email address. Ask an administrator to invite you."
                                .to_string(),
                        );
                    }
                }
            };
            if let Err(retry_after) =
                crate::rate_limit::check_oauth_new_identity(conf, provider, provider_user_id, email)
            {
                tracing::warn!(
                    provider,
                    key_type = "oauth-new-identity",
                    key_hash = crate::rate_limit::key_fingerprint(provider_user_id),
                    "OAuth new-user rate limit hit"
                );
                return Err(format!(
                    "Too many OAuth signup attempts. Please try again in {} minutes.",
                    retry_after.div_ceil(60).max(1)
                ));
            }

            let user_id = Uuid::now_v7();
            let user_auth_id = Uuid::now_v7();

            // Create user
            let user_name = name.unwrap_or("User");
            User::insert_user(db, &user_id, email, Some(user_name), Some(&user_id))
                .await
                .map_err(|e| super::logged_failure("Failed to create user", e))?;

            // Create OAuth authentication
            let auth_data = serde_json::json!({
                "provider_user_id": provider_user_id,
            });

            UserAuth::insert_user_auth(
                db,
                &user_auth_id,
                &user_id,
                provider,
                email,
                Some(&auth_data),
                &user_id,
            )
            .await
            .map_err(|e| super::logged_failure("Failed to create OAuth authentication", e))?;

            // Get the user record
            let user = User::get_user(db, &user_id)
                .await
                .map_err(|e| super::logged_failure("Failed to get created user", e))?;

            tracing::debug!("Created new user {} via {} OAuth", email, provider);
            Ok(OAuthSignin {
                user,
                is_new_user: true,
                admitted_by,
            })
        }
    }
}

/// Clear all OAuth-related cookies
fn clear_oauth_cookies(cookies: CookieJar) -> CookieJar {
    let cookie_names = [
        OAUTH_STATE_COOKIE_NAME,
        OAUTH_INVITE_COOKIE_NAME,
        OAUTH_NEXT_COOKIE_NAME,
        OAUTH_PLAN_COOKIE_NAME,
        OAUTH_BILLING_COOKIE_NAME,
        OAUTH_PENDING_COOKIE_NAME,
    ];

    let mut jar = cookies;
    for name in cookie_names {
        jar = jar.add(crate::auth::build_removal_cookie(name));
    }
    jar
}

/// Determine where to redirect after OAuth login/signup.
/// Async wrapper that fetches subscription state, then delegates to the pure function.
async fn determine_oauth_redirect(
    next_url: Option<&str>,
    plan: Option<&str>,
    billing: Option<&str>,
    is_new_user: bool,
    db: &DatabasePool,
    user: &User,
) -> String {
    let requested_billing = match billing {
        Some("annual") => "annual",
        _ => "monthly",
    };
    let already_on_requested_plan = if let Some(requested_plan) = plan
        && !is_new_user
    {
        let user_orgs = hot::db::org::Org::get_orgs_by_user(db, &user.user_id)
            .await
            .unwrap_or_default();

        let mut found = false;
        for org in user_orgs.iter().filter(|o| !o.is_child()) {
            if let Ok(sub) = hot::db::OrgPlan::get_by_org_id(db, &org.org_id).await
                && sub.is_active()
                && let Ok(active_plan) = sub.get_plan(db).await
                && active_plan.plan_id.as_deref() == Some(requested_plan)
                && (active_plan.is_free_plan() || sub.billing_period == requested_billing)
            {
                found = true;
                break;
            }
        }
        found
    } else {
        false
    };

    compute_oauth_redirect(
        next_url,
        plan,
        billing,
        is_new_user,
        already_on_requested_plan,
    )
}

/// Pure redirect logic — no I/O, fully testable.
/// Priority: new user -> claim-handle > explicit next URL > plan-based billing redirect > dashboard
fn compute_oauth_redirect(
    next_url: Option<&str>,
    plan: Option<&str>,
    billing: Option<&str>,
    is_new_user: bool,
    already_on_requested_plan: bool,
) -> String {
    // New OAuth users need to claim their handle first
    if is_new_user {
        let mut url = "/claim-handle".to_string();
        if let Some(plan_id) = plan {
            let billing_period = match billing {
                Some("annual") => "annual",
                _ => "monthly",
            };
            url = format!(
                "/claim-handle?plan={}&billing={}",
                urlencoding::encode(plan_id),
                billing_period
            );
        }
        return url;
    }

    if let Some(next) = next_url {
        return next.to_string();
    }

    if let Some(plan_id) = plan {
        let billing_period = match billing {
            Some("annual") => "annual",
            _ => "monthly",
        };

        if !already_on_requested_plan {
            return format!(
                "/billing/create-checkout-form?plan={}&billing={}",
                urlencoding::encode(plan_id),
                billing_period
            );
        }
    }

    "/".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An organization `slug` with an administrator, and an invitation to it.
    async fn invited_org(db: &DatabasePool, slug: &str, email: &str, code: &str) -> Uuid {
        let admin_id = Uuid::now_v7();
        User::insert_user(
            db,
            &admin_id,
            &format!("admin@{slug}.example.com"),
            Some("Admin"),
            Some(&admin_id),
        )
        .await
        .unwrap();
        let org_id = crate::handlers::create_org(db, &admin_id, slug, slug, "organization")
            .await
            .unwrap();
        hot::db::Invite::insert_invite(
            db,
            &Uuid::now_v7(),
            code,
            email,
            &org_id,
            1,
            &admin_id,
            chrono::Utc::now() + chrono::Duration::days(7),
        )
        .await
        .unwrap();
        org_id
    }

    #[tokio::test]
    async fn a_failed_sign_in_or_invite_shows_no_database_details() {
        let db = hot::db::test_db().await;
        let conf = hot::val!({"app": {"signup": "invite"}});
        invited_org(&db, "acme", "bob@corp.com", "bob-code").await;
        let admin_id = User::get_user_by_email(&db, "admin@acme.example.com")
            .await
            .unwrap()
            .user_id;
        let sign_in = || {
            handle_oauth_user(
                &db,
                &conf,
                "bob@corp.com",
                "google",
                "google-bob",
                None,
                Some("bob-code"),
            )
        };

        // Reasons the person can act on stay.
        let error = process_invite_code(&db, &admin_id, "bob-code").await;
        assert_eq!(
            error.unwrap_err(),
            "Unable to accept invite: Invite is not authorized for this account or user"
        );

        let DatabasePool::Sqlite(pool) = &db else {
            panic!("tests run on SQLite");
        };
        for (sql, failure) in [
            (
                "CREATE TRIGGER block_user BEFORE INSERT ON \"user\" \
                 BEGIN SELECT RAISE(ABORT, 'raw database text'); END",
                "Failed to create user",
            ),
            (
                "ALTER TABLE invite RENAME TO invite_away",
                "Failed to check invitations",
            ),
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
            assert_eq!(sign_in().await.err().as_deref(), Some(failure));
        }
        let error = process_invite_code(&db, &admin_id, "bob-code").await;
        assert_eq!(error.unwrap_err(), "Unable to accept invite");
    }

    #[tokio::test]
    async fn invite_only_oauth_admits_invited_addresses_in_any_case() {
        let db = hot::db::test_db().await;
        let conf = hot::val!({"app": {"signup": "invite"}});

        // Google reports addresses in lowercase; the invitation link names Bob.
        let acme = invited_org(&db, "acme", "Bob@Corp.com", "bob-code").await;
        let signin = handle_oauth_user(
            &db,
            &conf,
            "bob@corp.com",
            "google",
            "google-bob",
            Some("Bob"),
            Some("bob-code"),
        )
        .await
        .unwrap();
        assert!(signin.is_new_user);
        assert_eq!(signin.admitted_by.as_deref(), Some("bob-code"));
        process_invite_code(&db, &signin.user.user_id, "bob-code")
            .await
            .unwrap();
        let orgs = hot::db::org::Org::get_orgs_by_user(&db, &signin.user.user_id)
            .await
            .unwrap();
        assert!(orgs.iter().any(|org| org.org_id == acme));

        // Without the link, a pending invitation for the address admits it.
        invited_org(&db, "bcme", "carol@corp.com", "carol-code").await;
        let signin = handle_oauth_user(
            &db,
            &conf,
            "Carol@Corp.com",
            "github",
            "github-carol",
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(signin.admitted_by.as_deref(), Some("carol-code"));

        // The address need not match the invitation's capitals either, with
        // no link to name the invitation. Another spelling then reaches the
        // same account, which needs no invitation.
        invited_org(&db, "ccme", "Dana@Corp.com", "dana-code").await;
        let dana = handle_oauth_user(
            &db,
            &conf,
            "DANA@CORP.COM",
            "google",
            "google-dana-upper",
            None,
            None,
        )
        .await
        .unwrap();
        assert!(dana.is_new_user);
        assert_eq!(dana.admitted_by.as_deref(), Some("dana-code"));
        let again = handle_oauth_user(
            &db,
            &conf,
            "dana@corp.com",
            "github",
            "github-dana-lower",
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!again.is_new_user);
        assert_eq!(again.user.user_id, dana.user.user_id);
        assert_eq!(again.admitted_by, None);

        // Someone else's invitation admits nobody.
        assert!(
            handle_oauth_user(
                &db,
                &conf,
                "mallory@corp.com",
                "google",
                "google-mallory",
                None,
                Some("carol-code"),
            )
            .await
            .is_err()
        );
        assert!(
            User::get_user_by_email(&db, "mallory@corp.com")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn invite_only_oauth_refuses_invitations_that_cannot_apply() {
        let db = hot::db::test_db().await;
        let conf = hot::val!({"app": {"signup": "invite"}});
        let org_id = invited_org(&db, "acme", "eve@corp.com", "eve-code").await;
        let DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db is SQLite");
        };
        sqlx::query("UPDATE org SET lifecycle_state = 'suspended' WHERE org_id = ?")
            .bind(org_id)
            .execute(pool)
            .await
            .unwrap();
        for invite_code in [Some("eve-code"), None] {
            assert!(
                handle_oauth_user(
                    &db,
                    &conf,
                    "eve@corp.com",
                    "google",
                    "google-eve",
                    Some("Eve"),
                    invite_code,
                )
                .await
                .is_err()
            );
        }
        assert!(User::get_user_by_email(&db, "eve@corp.com").await.is_err());
    }

    #[test]
    fn invite_email_matches_verified_case_insensitive() {
        let verified = vec![
            "Work@Example.com".to_string(),
            "home@example.com".to_string(),
        ];
        let result = resolve_invite_email(Some("work@example.com"), &verified);
        // Provider casing wins
        assert_eq!(result, Some("Work@Example.com".to_string()));
    }

    #[test]
    fn invite_email_not_in_verified_list_is_no_match() {
        let verified = vec!["home@example.com".to_string()];
        assert_eq!(
            resolve_invite_email(Some("work@example.com"), &verified),
            None
        );
    }

    #[test]
    fn no_invite_email_is_no_match() {
        let verified = vec!["home@example.com".to_string()];
        assert_eq!(resolve_invite_email(None, &verified), None);
    }

    #[test]
    fn pending_selection_round_trips() {
        let pending = PendingEmailSelection {
            provider: "github".to_string(),
            provider_user_id: "12345".to_string(),
            name: Some("Test User".to_string()),
            emails: vec!["a@example.com".to_string(), "b@example.com".to_string()],
            exp: (chrono::Utc::now() + chrono::Duration::minutes(10)).timestamp() as usize,
        };
        let token = encode_pending_selection(&pending).unwrap();
        let decoded = decode_pending_selection(&token).unwrap();
        assert_eq!(decoded.provider_user_id, "12345");
        assert_eq!(decoded.emails, pending.emails);
    }

    #[test]
    fn expired_pending_selection_is_rejected() {
        let pending = PendingEmailSelection {
            provider: "github".to_string(),
            provider_user_id: "12345".to_string(),
            name: None,
            emails: vec!["a@example.com".to_string()],
            // Past the default 60s validation leeway
            exp: (chrono::Utc::now() - chrono::Duration::minutes(5)).timestamp() as usize,
        };
        let token = encode_pending_selection(&pending).unwrap();
        assert!(decode_pending_selection(&token).is_err());
    }

    #[test]
    fn tampered_pending_selection_is_rejected() {
        assert!(decode_pending_selection("not.a.jwt").is_err());
    }

    // New-user priority: new OAuth users must pick a handle before anything
    // else, so /claim-handle wins over both `next` and plan-based routing.
    // /claim-handle itself forwards to billing/next/dashboard once an org
    // exists (see claim_handle_handler + claim_handle_post_handler).

    #[test]
    fn new_user_with_plan_goes_to_claim_handle() {
        let result = compute_oauth_redirect(None, Some("hot-pro"), Some("annual"), true, false);
        assert_eq!(result, "/claim-handle?plan=hot-pro&billing=annual");
    }

    #[test]
    fn new_user_with_free_plan_goes_to_claim_handle() {
        let result = compute_oauth_redirect(None, Some("hot-free"), Some("monthly"), true, false);
        assert_eq!(result, "/claim-handle?plan=hot-free&billing=monthly");
    }

    #[test]
    fn new_user_no_plan_goes_to_claim_handle() {
        let result = compute_oauth_redirect(None, None, None, true, false);
        assert_eq!(result, "/claim-handle");
    }

    #[test]
    fn new_user_ignores_next_url() {
        // Even an explicit `next` loses to /claim-handle for new users —
        // they don't have an org yet, so `next` would 404 or redirect back.
        let result = compute_oauth_redirect(
            Some("/settings/profile"),
            Some("hot-pro"),
            Some("annual"),
            true,
            false,
        );
        assert_eq!(result, "/claim-handle?plan=hot-pro&billing=annual");
    }

    #[test]
    fn new_user_billing_defaults_to_monthly_when_absent() {
        let result = compute_oauth_redirect(None, Some("hot-free"), None, true, false);
        assert_eq!(result, "/claim-handle?plan=hot-free&billing=monthly");
    }

    // Existing-user paths.

    #[test]
    fn existing_user_next_url_takes_priority() {
        let result = compute_oauth_redirect(
            Some("/settings/profile"),
            Some("hot-pro"),
            Some("annual"),
            false,
            false,
        );
        assert_eq!(result, "/settings/profile");
    }

    #[test]
    fn existing_user_with_plan_and_no_sub_goes_to_billing() {
        let result = compute_oauth_redirect(None, Some("hot-pro"), Some("monthly"), false, false);
        assert_eq!(
            result,
            "/billing/create-checkout-form?plan=hot-pro&billing=monthly"
        );
    }

    #[test]
    fn existing_user_with_plan_and_active_sub_goes_to_dashboard() {
        let result = compute_oauth_redirect(None, Some("hot-pro"), Some("annual"), false, true);
        assert_eq!(result, "/");
    }

    #[test]
    fn existing_user_no_plan_goes_to_dashboard() {
        let result = compute_oauth_redirect(None, None, None, false, true);
        assert_eq!(result, "/");
    }

    #[test]
    fn next_url_wins_over_plan_for_existing_user_without_sub() {
        let result = compute_oauth_redirect(
            Some("/@acme/billing"),
            Some("hot-pro"),
            Some("annual"),
            false,
            false,
        );
        assert_eq!(result, "/@acme/billing");
    }

    #[tokio::test]
    async fn oauth_rejects_mismatched_provider_user_id_for_same_email() {
        let db = hot::db::test_db().await;
        let conf = hot::val!({});

        // First sign-in creates the user and links google-owner
        let first = handle_oauth_user(
            &db,
            &conf,
            "victim@example.com",
            "google",
            "google-owner",
            Some("Victim"),
            None,
        )
        .await
        .expect("initial OAuth signup succeeds");

        // Second sign-in with the same email + provider but different provider_user_id MUST fail
        let err = handle_oauth_user(
            &db,
            &conf,
            "victim@example.com",
            "google",
            "google-attacker",
            Some("Attacker"),
            None,
        )
        .await
        .err()
        .expect("mismatched provider_user_id must be rejected");
        assert!(err.contains("different account"), "{err}");

        // Original provider_user_id still succeeds
        let ok = handle_oauth_user(
            &db,
            &conf,
            "victim@example.com",
            "google",
            "google-owner",
            Some("Victim"),
            None,
        )
        .await
        .expect("matching provider_user_id succeeds");
        assert_eq!(ok.user.user_id, first.user.user_id);
    }

    #[tokio::test]
    async fn oauth_rejects_deactivated_user() {
        let db = hot::db::test_db().await;
        let conf = hot::val!({});

        let created = handle_oauth_user(
            &db,
            &conf,
            "deactivated@example.com",
            "google",
            "google-deactivated",
            Some("Deactivated"),
            None,
        )
        .await
        .unwrap();

        let DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db is SQLite");
        };
        sqlx::query("UPDATE \"user\" SET active = 0 WHERE user_id = ?")
            .bind(created.user.user_id)
            .execute(pool)
            .await
            .unwrap();

        // Rejected via provider_user_id lookup
        assert!(
            handle_oauth_user(
                &db,
                &conf,
                "deactivated@example.com",
                "google",
                "google-deactivated",
                Some("Deactivated"),
                None,
            )
            .await
            .is_err()
        );

        // Also rejected via email lookup (e.g. a different provider)
        assert!(
            handle_oauth_user(
                &db,
                &conf,
                "deactivated@example.com",
                "github",
                "github-deactivated",
                Some("Deactivated"),
                None,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn oauth_existing_free_user_requesting_paid_plan_goes_to_checkout() {
        let db = hot::db::test_db().await;
        let DatabasePool::Sqlite(pool) = &db else {
            panic!("test_db is SQLite");
        };

        let free_plan = Uuid::now_v7();
        let pro_plan = Uuid::now_v7();
        sqlx::query("INSERT INTO plan (plan_uuid, plan_id, plan_name, base_price_monthly_cents, base_price_annual_cents, sort_order, active, features) VALUES (?, 'hot-free', 'Free', 0, 0, 1, 1, '{}')")
            .bind(free_plan)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO plan (plan_uuid, plan_id, plan_name, base_price_monthly_cents, base_price_annual_cents, sort_order, active, features) VALUES (?, 'hot-cloud-pro', 'Pro', 10000, 100000, 2, 1, '{}')")
            .bind(pro_plan)
            .execute(pool)
            .await
            .unwrap();

        let user_id = Uuid::now_v7();
        User::insert_user(
            &db,
            &user_id,
            "free@example.com",
            Some("Free"),
            Some(&user_id),
        )
        .await
        .unwrap();
        let user = User::get_user(&db, &user_id).await.unwrap();
        let org_id =
            crate::handlers::create_org(&db, &user_id, "Free Org", "free-org", "individual")
                .await
                .unwrap();
        let org_plan = hot::db::OrgPlan::create(
            &db,
            &org_id,
            &free_plan,
            hot::db::BillingPeriod::Monthly,
            &user_id,
        )
        .await
        .unwrap();
        hot::db::OrgPlan::activate_free(&db, &org_plan.org_plan_id)
            .await
            .unwrap();

        // Already on hot-free -> requesting hot-free lands on dashboard.
        assert_eq!(
            determine_oauth_redirect(None, Some("hot-free"), Some("monthly"), false, &db, &user)
                .await,
            "/"
        );

        // Requesting hot-cloud-pro while on hot-free must redirect to checkout, not dashboard.
        assert_eq!(
            determine_oauth_redirect(
                None,
                Some("hot-cloud-pro"),
                Some("annual"),
                false,
                &db,
                &user
            )
            .await,
            "/billing/create-checkout-form?plan=hot-cloud-pro&billing=annual"
        );

        // Once upgraded to hot-cloud-pro monthly, requesting monthly lands on dashboard
        // while requesting annual goes to checkout.
        let now = chrono::Utc::now();
        hot::db::OrgPlan::update_after_checkout(
            &db,
            &org_plan.org_plan_id,
            &pro_plan,
            "monthly",
            now,
            now + chrono::Duration::days(30),
            &user_id,
        )
        .await
        .unwrap();

        assert_eq!(
            determine_oauth_redirect(
                None,
                Some("hot-cloud-pro"),
                Some("monthly"),
                false,
                &db,
                &user
            )
            .await,
            "/"
        );
        assert_eq!(
            determine_oauth_redirect(
                None,
                Some("hot-cloud-pro"),
                Some("annual"),
                false,
                &db,
                &user
            )
            .await,
            "/billing/create-checkout-form?plan=hot-cloud-pro&billing=annual"
        );
    }
}
