use crate::auth::Session;
use crate::billing_provider::{
    BillingCheckoutRequest, BillingCheckoutSuccessRequest, BillingSubscriptionActionRequest,
    BillingWebhookRequest, billing_provider,
};
use ahash::AHashMap;
use askama::Template;
use axum::extract::Extension;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, Redirect};
use hot::db::{DatabasePool, OrgPlan, OrgUser, Plan, PlanError};
use hot::val::Val;
use serde::Deserialize;
use std::sync::Arc;

/// Check if user is org admin (role_id 2 = admin)
pub(super) async fn is_org_admin(
    db: &DatabasePool,
    user_id: &uuid::Uuid,
    org_id: &uuid::Uuid,
) -> bool {
    hot::db::Org::resolve_user_access(db, org_id, user_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|access| access.can_manage_account && access.root_org_id == *org_id)
}

fn billing_unavailable() -> (StatusCode, String) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Hot Cloud billing is not enabled for this build or product mode".to_string(),
    )
}

fn billing_error(err: crate::billing_provider::BillingProviderError) -> (StatusCode, String) {
    err.into_status_message()
}

pub(super) fn validate_billing_period(raw: &str) -> Result<&'static str, (StatusCode, String)> {
    match raw {
        "monthly" => Ok("monthly"),
        "annual" => Ok("annual"),
        _ => Err((
            StatusCode::BAD_REQUEST,
            "Invalid billing period; expected 'monthly' or 'annual'".to_string(),
        )),
    }
}

fn is_missing_subscription(err: &PlanError) -> bool {
    matches!(err, PlanError::NotFound)
}

async fn checkout_success_redirect(
    db: &DatabasePool,
    jar: axum_extra::extract::CookieJar,
    org_id: uuid::Uuid,
    org_slug: &str,
) -> (axum_extra::extract::CookieJar, Redirect) {
    let org_cookie = crate::auth::build_cookie(
        crate::auth::current_org_cookie_name(),
        org_id.to_string(),
        time::Duration::days(30),
    );

    let mut jar = jar.add(org_cookie);

    if let Ok(envs) = hot::db::env::Env::get_envs_by_org(db, &org_id).await
        && let Some(first_env) = envs.first()
    {
        let env_cookie = crate::auth::build_cookie(
            crate::auth::current_env_cookie_name(),
            first_env.env_id.to_string(),
            time::Duration::days(30),
        );
        jar = jar.add(env_cookie);
    }

    (
        jar,
        Redirect::to(&format!("/@{}/billing?success=1", org_slug)),
    )
}

#[derive(Deserialize)]
pub struct CreateCheckoutForm {
    pub plan_id: String,
    pub billing_period: String,
}

/// Create billing checkout session.
pub async fn create_checkout_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
    Form(form): Form<CreateCheckoutForm>,
) -> Result<Redirect, (StatusCode, String)> {
    if !hot::product::billing_enabled(&conf) {
        return Err(billing_unavailable());
    }

    let org = session.current_org.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No organization selected".to_string(),
    ))?;

    if !is_org_admin(&db, &session.user.user_id, &org.org_id).await {
        return Err((
            StatusCode::FORBIDDEN,
            "Only organization admins can manage billing".to_string(),
        ));
    }
    let db = Arc::new(db.with_scope(hot::db::DatabaseScope::Maintenance {
        operation: hot::db::MaintenanceOperation::Billing,
        org_id: Some(org.org_id),
    }));

    if let Err(retry_after) =
        crate::rate_limit::check_checkout(&conf, &session.user.user_id, &org.org_id, &form.plan_id)
    {
        tracing::warn!(
            key_type = "checkout",
            key_hash = crate::rate_limit::key_fingerprint(&format!(
                "{}:{}:{}",
                session.user.user_id, org.org_id, form.plan_id
            )),
            "Checkout rate limit hit"
        );
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Too many checkout attempts. Please try again in {} minutes.",
                retry_after.div_ceil(60).max(1)
            ),
        ));
    }

    let billing_period = validate_billing_period(&form.billing_period)?;

    let checkout_url = billing_provider()
        .create_checkout(BillingCheckoutRequest {
            db: &db,
            conf: &conf,
            org_id: org.org_id,
            org_slug: &org.slug,
            org_name: &org.name,
            user_id: session.user.user_id,
            user_email: &session.user.email,
            plan_id: &form.plan_id,
            billing_period,
        })
        .await
        .map_err(billing_error)?;

    Ok(Redirect::to(&checkout_url))
}

/// Success page after billing checkout - redirects to dashboard.
pub async fn checkout_success_handler(
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(conf): axum::extract::Extension<Val>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
    Query(params): Query<AHashMap<String, String>>,
    jar: axum_extra::extract::CookieJar,
) -> Result<(axum_extra::extract::CookieJar, Redirect), Redirect> {
    if let Some(session_id) = params.get("session_id") {
        match billing_provider()
            .checkout_success(BillingCheckoutSuccessRequest {
                db: &db,
                conf: &conf,
                user_id: session.user.user_id,
                session_id,
            })
            .await
        {
            Ok(Some(success)) => {
                let env_db = hot::db::org::Org::billing_scope(&db, &success.org_id)
                    .await
                    .unwrap_or_else(|_| (*db).clone());
                return Ok(checkout_success_redirect(
                    &env_db,
                    jar,
                    success.org_id,
                    &success.org_slug,
                )
                .await);
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("Billing checkout success provider failed: {}", err.message);
            }
        }
    }

    Err(Redirect::to("/?success=1"))
}

/// Cancel page if user cancels billing checkout.
pub async fn checkout_cancel_handler(
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Redirect {
    // Redirect back to current org's billing page
    if let Some(ref org) = session.current_org {
        Redirect::to(&format!("/@{}/billing", org.slug))
    } else {
        Redirect::to("/")
    }
}

/// View subscription/billing page for account overview
pub async fn account_billing_handler(
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    use crate::templates;

    // Get all organizations the user belongs to
    let user_orgs_data = match hot::db::org::Org::get_orgs_by_user(&db, &session.user.user_id).await
    {
        Ok(orgs) => orgs,
        Err(e) => {
            tracing::error!(
                "Failed to get organizations for user {}: {}",
                session.user.user_id,
                e
            );
            Vec::new()
        }
    };

    // For each org, get the subscription and plan
    let mut user_orgs = Vec::new();
    for org in user_orgs_data {
        if org.is_child() || !is_org_admin(&db, &session.user.user_id, &org.org_id).await {
            continue;
        }
        let subscription = match OrgPlan::get_by_org_id(&db, &org.org_id).await {
            Ok(sub) => Some(sub),
            Err(e) => {
                // Not finding a subscription is expected, but log other errors
                if !is_missing_subscription(&e) {
                    tracing::error!("Failed to get subscription for org {}: {}", org.org_id, e);
                }
                None
            }
        };
        let plan = if let Some(ref sub) = subscription {
            match Plan::get_by_id(&db, &sub.plan_uuid).await {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::error!("Failed to get subscription plan {}: {}", sub.plan_uuid, e);
                    None
                }
            }
        } else {
            None
        };

        user_orgs.push(templates::OrgWithBilling {
            org,
            subscription,
            plan,
        });
    }

    let template = templates::Billing {
        title: "Billing",
        billing_enabled: true,
        page_context: templates::PrivatePageContext::new("billing", &session),
        user_orgs,
    };

    Ok(Html(
        template
            .render()
            .unwrap_or_else(|_| "Template error".into()),
    ))
}

/// View subscription/billing page for organization
pub async fn view_billing_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    Query(params): Query<AHashMap<String, String>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    use crate::templates;

    // Get current org
    let org = session.current_org.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No organization selected".to_string(),
    ))?;

    // Check if user is org admin
    if !is_org_admin(&db, &session.user.user_id, &org.org_id).await {
        return Err((
            StatusCode::FORBIDDEN,
            "Only organization admins can view billing".to_string(),
        ));
    }
    let db = Arc::new(db.with_scope(hot::db::DatabaseScope::Maintenance {
        operation: hot::db::MaintenanceOperation::Billing,
        org_id: Some(org.org_id),
    }));

    // Get current subscription
    let subscription = match OrgPlan::get_by_org_id(&db, &org.org_id).await {
        Ok(sub) => Some(sub),
        Err(e) => {
            // Not finding a subscription is expected, but log other errors
            if !is_missing_subscription(&e) {
                tracing::error!("Failed to get subscription for org {}: {}", org.org_id, e);
            }
            None
        }
    };

    let plan = if let Some(ref sub) = subscription {
        match Plan::get_by_id(&db, &sub.plan_uuid).await {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!("Failed to get subscription plan {}: {}", sub.plan_uuid, e);
                None
            }
        }
    } else {
        None
    };

    // Check for success/cancel/reactivated/updated messages
    // Only show full success message if subscription is actually active
    let subscription_is_active = subscription.as_ref().is_some_and(|s| s.is_active());
    let success_message = if params.contains_key("success") {
        if subscription_is_active {
            "Your subscription is now active."
        } else {
            // Payment completed but subscription not yet active - show processing message
            // The template will handle showing a refresh state
            "processing"
        }
    } else if params.contains_key("updated") {
        "Your subscription plan has been updated."
    } else if params.contains_key("cancelled") {
        "Your subscription has been cancelled and will remain active until the end of the current billing period."
    } else if params.contains_key("reactivated") {
        "Your subscription has been reactivated."
    } else {
        ""
    };
    let error_message = if params.contains_key("checkout_error") {
        "We couldn't start checkout right now. Please select a plan below to try again or contact support."
    } else {
        ""
    };

    let billing_provider_configured =
        hot::product::billing_enabled(&conf) && billing_provider().is_configured(&conf);

    let billing_details = if billing_provider_configured && let Some(ref sub) = subscription {
        match billing_provider()
            .subscription_details(BillingSubscriptionActionRequest {
                db: &db,
                conf: &conf,
                org_plan: sub,
            })
            .await
        {
            Ok(details) => details,
            Err(err) => {
                tracing::warn!(
                    "Failed to load billing provider details for org {}: {}",
                    org.org_id,
                    err.message
                );
                Default::default()
            }
        }
    } else {
        Default::default()
    };

    let mut breadcrumbs = templates::build_base_breadcrumbs_without_env(&session);
    breadcrumbs.push(templates::BreadcrumbItem::current("Billing".to_string()));

    let template = templates::OrgBilling {
        title: "Billing",
        page_context: templates::PrivatePageContext::for_org_page("billing", &session, breadcrumbs),
        org,
        subscription,
        plan,
        success_message,
        error_message,
        billing_provider_configured,
        cancel_at_period_end: billing_details.cancel_at_period_end,
        has_provider_subscription: billing_details.has_provider_subscription,
    };

    Ok(Html(
        template
            .render()
            .unwrap_or_else(|_| "Template error".into()),
    ))
}

/// View usage page for organization (lightweight shell with lazy-loaded stats)
pub async fn view_usage_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    use crate::templates;
    use chrono::Utc;
    use hot::db::{Features, Plan};

    // Get current org
    let org = session.current_org.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No organization selected".to_string(),
    ))?;

    // Get current subscription and plan (lightweight queries)
    let subscription = OrgPlan::get_by_org_id(&db, &org.org_id).await.ok();

    let plan = if let Some(ref sub) = subscription {
        Plan::get_by_id(&db, &sub.plan_uuid).await.ok()
    } else {
        None
    };

    // Resolve features (hosted billing must not grant unlimited on missing org_plan)
    let features = if hot::product::billing_enabled(&conf) {
        Features::resolve_for_hosted_org(&db, &org.org_id).await
    } else {
        Features::resolve_for_org(&db, &org.org_id).await
    };

    // Match the monthly window run and compute admission count from.
    // Unsubscribed local accounts use the calendar month.
    let month_start = hot::db::subscription::monthly_usage_start(
        Utc::now(),
        subscription
            .as_ref()
            .and_then(|subscription| subscription.current_period_start),
        subscription
            .as_ref()
            .and_then(|subscription| subscription.current_period_end),
    );

    // The stats partial covers the whole account only for a root
    // administrator; everyone else sees this org's own usage.
    let account_wide =
        !org.is_child() && is_org_admin(&db, &session.user.user_id, &org.org_id).await;

    // Determine if user can upgrade (false for Scale plan)
    let can_upgrade = if !account_wide || hot::product::is_no_nag(&conf) {
        false
    } else if hot::product::billing_enabled(&conf) {
        plan.as_ref()
            .map(|p| !p.plan_name.contains("Scale") && !p.plan_name.contains("Self-Host"))
            .unwrap_or(true)
    } else {
        hot::product::should_show_cloud_upsells(&conf)
    };

    let mut breadcrumbs = templates::build_base_breadcrumbs_without_env(&session);
    breadcrumbs.push(templates::BreadcrumbItem::current("Usage".to_string()));

    let template = templates::OrgUsage {
        title: "Usage",
        page_context: templates::PrivatePageContext::for_org_page("usage", &session, breadcrumbs),
        org,
        plan,
        features,
        month_start,
        can_upgrade,
        account_wide,
    };

    Ok(Html(
        template
            .render()
            .unwrap_or_else(|_| "Template error".into()),
    ))
}

/// Fetch usage stats via HTMX (returns partial HTML)
pub async fn usage_stats_handler(
    State(db): State<Arc<DatabasePool>>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Html<String>, (StatusCode, String)> {
    use crate::templates;
    use chrono::Utc;
    use hot::db::{Features, OrgUsageStats, Plan};

    // Get current org
    let org = session.current_org.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No organization selected".to_string(),
    ))?;

    // Get current subscription and plan
    let subscription = OrgPlan::get_by_org_id(&db, &org.org_id).await.ok();

    let plan = if let Some(ref sub) = subscription {
        Plan::get_by_id(&db, &sub.plan_uuid).await.ok()
    } else {
        None
    };

    // Resolve features (hosted billing must not grant unlimited on missing org_plan)
    let features = if session.billing_enabled {
        Features::resolve_for_hosted_org(&db, &org.org_id).await
    } else {
        Features::resolve_for_org(&db, &org.org_id).await
    };

    // Use the same monthly window as admission, including mid-month renewals.
    let month_start = hot::db::subscription::monthly_usage_start(
        Utc::now(),
        subscription
            .as_ref()
            .and_then(|subscription| subscription.current_period_start),
        subscription
            .as_ref()
            .and_then(|subscription| subscription.current_period_end),
    );

    // Get call retention days from features
    let retention_days = features.call_retention_days();

    // Calculate real-time usage stats
    let usage_result =
        if !org.is_child() && is_org_admin(&db, &session.user.user_id, &org.org_id).await {
            OrgUsageStats::calculate_account(&db, &org.org_id, month_start, retention_days).await
        } else {
            let read = db.with_scope(hot::db::DatabaseScope::ReadSet {
                org_ids: vec![org.org_id],
                env_ids: session
                    .current_org_envs
                    .iter()
                    .filter(|env| env.org_id == org.org_id)
                    .map(|env| env.env_id)
                    .collect(),
            });
            OrgUsageStats::calculate(&read, &org.org_id, month_start, retention_days).await
        };
    let usage = usage_result.map_err(|e| {
        tracing::error!(
            "Failed to calculate usage stats for org {}: {}",
            org.org_id,
            e
        );
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to calculate usage".to_string(),
        )
    })?;

    // Determine if user can upgrade (false for Scale plan and no-nag self-host).
    let can_upgrade = if org.is_child()
        || !is_org_admin(&db, &session.user.user_id, &org.org_id).await
        || session.is_self_host_experience()
    {
        false
    } else if session.billing_enabled {
        plan.as_ref()
            .map(|p| !p.plan_name.contains("Scale") && !p.plan_name.contains("Self-Host"))
            .unwrap_or(true)
    } else {
        session.is_local_dev_experience()
    };

    let template = templates::OrgUsageStats {
        org,
        plan,
        features,
        usage,
        month_start,
        can_upgrade,
        is_local_dev: !session.billing_enabled,
    };

    Ok(Html(
        template
            .render()
            .unwrap_or_else(|_| "Template error".into()),
    ))
}

/// Cancel subscription (at period end)
pub async fn cancel_subscription_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Redirect, (StatusCode, String)> {
    if !hot::product::billing_enabled(&conf) {
        return Err(billing_unavailable());
    }

    let org = session.current_org.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No organization selected".to_string(),
    ))?;

    if !is_org_admin(&db, &session.user.user_id, &org.org_id).await {
        return Err((
            StatusCode::FORBIDDEN,
            "Only organization admins can manage billing".to_string(),
        ));
    }
    let db = Arc::new(db.with_scope(hot::db::DatabaseScope::Maintenance {
        operation: hot::db::MaintenanceOperation::Billing,
        org_id: Some(org.org_id),
    }));

    let subscription = OrgPlan::get_by_org_id(&db, &org.org_id)
        .await
        .map_err(|e| {
            tracing::error!(
                "Failed to get subscription for org {} during cancel: {}",
                org.org_id,
                e
            );
            (StatusCode::NOT_FOUND, "No subscription found".to_string())
        })?;

    if !subscription.is_active() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Only active subscriptions can be cancelled".to_string(),
        ));
    }

    billing_provider()
        .cancel_subscription(BillingSubscriptionActionRequest {
            db: &db,
            conf: &conf,
            org_plan: &subscription,
        })
        .await
        .map_err(billing_error)?;

    OrgPlan::mark_cancel_at_period_end(&db, &subscription.org_plan_id, &session.user.user_id)
        .await
        .map_err(|e| super::internal_error("Failed to update the subscription", e))?;

    let plan_name = if let Ok(plan) = Plan::get_by_id(&db, &subscription.plan_uuid).await {
        plan.plan_name
    } else {
        "Hot Cloud".to_string()
    };
    let period_end = subscription
        .current_period_end
        .map(|d| d.format("%B %d, %Y").to_string())
        .unwrap_or_else(|| "the end of your billing period".to_string());
    send_subscription_email(
        &db,
        &conf,
        &org.org_id,
        &org.name,
        &plan_name,
        Some(&period_end),
        false,
    )
    .await;

    Ok(Redirect::to(&format!(
        "/@{}/billing?cancelled=true",
        org.slug
    )))
}

/// Reactivate a subscription that was scheduled to cancel
pub async fn reactivate_subscription_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    axum::extract::Extension(session): axum::extract::Extension<Session>,
) -> Result<Redirect, (StatusCode, String)> {
    if !hot::product::billing_enabled(&conf) {
        return Err(billing_unavailable());
    }

    let org = session.current_org.as_ref().ok_or((
        StatusCode::BAD_REQUEST,
        "No organization selected".to_string(),
    ))?;

    if !is_org_admin(&db, &session.user.user_id, &org.org_id).await {
        return Err((
            StatusCode::FORBIDDEN,
            "Only organization admins can manage billing".to_string(),
        ));
    }
    let db = Arc::new(db.with_scope(hot::db::DatabaseScope::Maintenance {
        operation: hot::db::MaintenanceOperation::Billing,
        org_id: Some(org.org_id),
    }));

    let subscription = OrgPlan::get_by_org_id(&db, &org.org_id)
        .await
        .map_err(|e| {
            tracing::error!(
                "Failed to get subscription for org {} during reactivate: {}",
                org.org_id,
                e
            );
            (StatusCode::NOT_FOUND, "No subscription found".to_string())
        })?;

    if !subscription.is_active() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Only active subscriptions scheduled for cancellation can be reactivated. Please choose a plan to subscribe.".to_string(),
        ));
    }

    billing_provider()
        .reactivate_subscription(BillingSubscriptionActionRequest {
            db: &db,
            conf: &conf,
            org_plan: &subscription,
        })
        .await
        .map_err(billing_error)?;

    OrgPlan::reactivate(&db, &subscription.org_plan_id, &session.user.user_id)
        .await
        .map_err(|e| super::internal_error("Failed to update the subscription", e))?;

    let plan_name = if let Ok(plan) = Plan::get_by_id(&db, &subscription.plan_uuid).await {
        plan.plan_name
    } else {
        "Hot Cloud".to_string()
    };
    send_subscription_email(&db, &conf, &org.org_id, &org.name, &plan_name, None, true).await;

    Ok(Redirect::to(&format!(
        "/@{}/billing?reactivated=true",
        org.slug
    )))
}

/// Billing provider webhook handler.
pub async fn billing_webhook_handler(
    State(db): State<Arc<DatabasePool>>,
    Extension(conf): Extension<Val>,
    headers: HeaderMap,
    body: String,
) -> Result<StatusCode, (StatusCode, String)> {
    if !hot::product::billing_enabled(&conf) {
        return Err(billing_unavailable());
    }

    // The route runs before any account is known. Providers verify the
    // callback, resolve its account, then use `Org::billing_scope`.
    hot::db::with_database_scope(
        hot::db::DatabaseScope::Bootstrap(hot::db::BootstrapOperation::BillingWebhook),
        billing_provider().handle_webhook(BillingWebhookRequest {
            db: &db,
            conf: &conf,
            headers: &headers,
            body: &body,
        }),
    )
    .await
    .map_err(billing_error)?;

    Ok(StatusCode::OK)
}

/// Send welcome email after successful checkout (best effort)
pub async fn send_welcome_email_for_checkout(
    db: &DatabasePool,
    conf: &Val,
    org_id: &uuid::Uuid,
    plan_uuid: &uuid::Uuid,
) {
    use crate::email::{AppEmailEnqueuer, AppEmailSender};

    // Get org details
    let org = match hot::db::org::Org::get_org(db, org_id).await {
        Ok(org) => org,
        Err(e) => {
            tracing::warn!("Could not get org {} for welcome email: {}", org_id, e);
            return;
        }
    };

    let plan = match Plan::get_by_id(db, plan_uuid).await {
        Ok(plan) => plan,
        Err(e) => {
            tracing::warn!("Could not get plan {} for welcome email: {}", plan_uuid, e);
            return;
        }
    };

    // Get an admin user for this org to send the email to
    let org_users = match OrgUser::get_admins_for_org(db, org_id).await {
        Ok(users) => users,
        Err(e) => {
            tracing::warn!("Could not get org admins for welcome email: {}", e);
            return;
        }
    };

    if org_users.is_empty() {
        tracing::warn!(
            "No admin users found for org {} - skipping welcome email",
            org_id
        );
        return;
    }

    // Enqueue welcome email to all admins
    let email_enqueuer = AppEmailEnqueuer::from_conf(std::sync::Arc::new(db.clone()), conf);

    for org_user in org_users {
        // Get user details
        let user = match hot::db::User::get_user(db, &org_user.user_id).await {
            Ok(user) => user,
            Err(e) => {
                tracing::warn!(
                    "Could not get user {} for welcome email: {}",
                    org_user.user_id,
                    e
                );
                continue;
            }
        };

        if let Err(e) = email_enqueuer
            .send_welcome_email(
                &user.email,
                user.name.as_deref(),
                &org.name,
                &plan.plan_name,
            )
            .await
        {
            tracing::warn!("Failed to enqueue welcome email to {}: {}", user.email, e);
        }
    }
}

/// Send subscription cancellation or reactivation email to all org admins (best effort)
pub async fn send_subscription_email(
    db: &DatabasePool,
    conf: &Val,
    org_id: &uuid::Uuid,
    org_name: &str,
    plan_name: &str,
    period_end: Option<&str>,
    is_reactivation: bool,
) {
    use crate::email::{AppEmailEnqueuer, AppEmailSender};

    // Get admin users for this org
    let org_users = match OrgUser::get_admins_for_org(db, org_id).await {
        Ok(users) => users,
        Err(e) => {
            tracing::warn!("Could not get org admins for subscription email: {}", e);
            return;
        }
    };

    if org_users.is_empty() {
        tracing::warn!(
            "No admin users found for org {} - skipping subscription email",
            org_id
        );
        return;
    }

    let email_enqueuer = AppEmailEnqueuer::from_conf(std::sync::Arc::new(db.clone()), conf);

    let email_type = if is_reactivation {
        "reactivation"
    } else {
        "cancellation"
    };

    for org_user in org_users {
        // Get user details
        let user = match hot::db::User::get_user(db, &org_user.user_id).await {
            Ok(user) => user,
            Err(e) => {
                tracing::warn!(
                    "Could not get user {} for {} email: {}",
                    org_user.user_id,
                    email_type,
                    e
                );
                continue;
            }
        };

        let result = if is_reactivation {
            email_enqueuer
                .send_reactivation_email(&user.email, user.name.as_deref(), org_name, plan_name)
                .await
        } else {
            email_enqueuer
                .send_cancellation_email(
                    &user.email,
                    user.name.as_deref(),
                    org_name,
                    plan_name,
                    period_end.unwrap_or("the end of your billing period"),
                )
                .await
        };

        if let Err(e) = result {
            tracing::warn!(
                "Failed to enqueue {} email to {}: {}",
                email_type,
                user.email,
                e
            );
        }
    }
}
