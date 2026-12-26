//! `hot scheduler` — periodic-job scheduler daemon.

use std::str::FromStr;
use std::time::Duration;

use hot::data::serialization::Serialization;
use hot::queue::QueueType;
use hot::val::Val;
use tokio::sync::mpsc;
use tracing::{debug, error, info};

use crate::Env;
use crate::build_info;

/// How long a service that starts after the scheduler waits for its first sync.
const INITIAL_SYNC_TIMEOUT: Duration = Duration::from_secs(2);

/// Wait for the message [`run_scheduler`] sends after its first schedule sync.
/// Returns at once when the scheduler stops without one, and after
/// `INITIAL_SYNC_TIMEOUT` when it is held up, as by a slow database.
pub(crate) async fn wait_for_initial_sync(mut initial_sync: mpsc::Receiver<()>) {
    if tokio::time::timeout(INITIAL_SYNC_TIMEOUT, initial_sync.recv())
        .await
        .is_err()
    {
        debug!("hot.dev: SCHEDULER has not finished its first sync; not waiting for it");
    }
}

pub(crate) async fn run_scheduler(env: Env, conf: Val, initial_sync: Option<mpsc::Sender<()>>) {
    info!(
        "hot.dev: SCHEDULER starting, version: {} ({})",
        build_info::VERSION,
        build_info::git_sha_short()
    );

    // A standalone scheduler that stops on an error, such as losing its
    // singleton lock, exits non-zero so its supervisor restarts it.
    let exit_on_error = matches!(env, Env::Production);
    let failed = move || {
        if exit_on_error {
            std::process::exit(1);
        }
    };

    // Extract configuration values from conf
    let queue_type = QueueType::from_str(&conf.get_str("queue.type")).unwrap_or(QueueType::Memory);

    let redis_uri_str = conf.get_str("redis.uri");
    let redis_uri = if redis_uri_str == "null" || redis_uri_str.is_empty() {
        None
    } else {
        Some(redis_uri_str)
    };

    // Check for cluster mode configuration
    let redis_cluster = conf.get_bool_or_default("redis.cluster", false);

    let serialization =
        Serialization::from_str(&conf.get_str("serialization.type")).unwrap_or_default();

    // Create database connection for schedule sync
    debug!("hot.dev: SCHEDULER verifying database connectivity");
    let db = match hot::db::create_db_pool(&conf).await {
        Ok(pool) => {
            // Test the database connection
            match hot::db::test_connection(&pool).await {
                Ok(_) => {
                    debug!("hot.dev: SCHEDULER successfully connected to database");
                    Some(pool)
                }
                Err(e) => {
                    error!(
                        "hot.dev: SCHEDULER failed to verify database connection: {}",
                        e
                    );
                    failed();
                    return;
                }
            }
        }
        Err(e) => {
            error!("hot.dev: SCHEDULER failed to create database pool: {}", e);
            failed();
            return;
        }
    };

    let selected_env = if matches!(env, Env::Development) {
        match crate::profile::resolve_cli_identity(db.as_ref().expect("connected database"), &conf)
            .await
        {
            Ok((_, env_id, _)) => Some(env_id),
            Err(error) => {
                error!(%error, "Cannot resolve development scheduler profile");
                return;
            }
        }
    } else {
        None
    };

    let scheduler_conf = conf.get("scheduler");

    // Extract scheduler intervals from configuration.
    let sync_interval_seconds = scheduler_conf.as_ref().map(|scheduler| {
        scheduler
            .get_int_or_default("sync-interval-seconds", 30)
            .max(1) as u64
    });
    let retry_interval_seconds = scheduler_conf.as_ref().map(|scheduler| {
        scheduler
            .get_int_or_default("retry-interval-seconds", 1)
            .max(1) as u64
    });
    let at_interval_seconds = scheduler_conf.as_ref().map(|scheduler| {
        scheduler
            .get_int_or_default("at-interval-seconds", 1)
            .max(1) as u64
    });
    let singleton = scheduler_conf
        .as_ref()
        .map(|scheduler| scheduler.get_bool_or_default("singleton", true))
        .unwrap_or(true);

    // Extract backfill setting from configuration (default to false)
    let backfill_enabled = if let Some(scheduler) = scheduler_conf {
        scheduler.get_bool_or_default("backfill", false)
    } else {
        false
    };

    let schedule_policy = hot::db::SchedulePolicy::from_conf(&conf);
    // Rewritten while the scheduler dispatches, for a supervisor's health check.
    let heartbeat_file = Some(conf.get_str_or_default("scheduler.heartbeat-path", ""))
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from);

    // `hot dev` and integration `hot test` restart a scheduler that lost its
    // lock, so a brief database stall doesn't end scheduling for the session.
    let restart = matches!(env, Env::Development);
    let server = tokio::spawn(async move {
        let start = || {
            hot_scheduler::server::run_for_environment(
                queue_type,
                redis_uri.clone(),
                redis_cluster,
                serialization,
                db.clone(),
                sync_interval_seconds,
                retry_interval_seconds,
                at_interval_seconds,
                backfill_enabled,
                schedule_policy,
                singleton,
                selected_env,
                heartbeat_file.clone(),
                initial_sync.clone(),
            )
        };
        let result = if restart {
            hot_scheduler::server::run_restarting(start).await
        } else {
            start().await
        };
        match result {
            Ok(_) => info!("hot.dev: SCHEDULER shut down"),
            Err(e) => {
                error!("hot.dev: Scheduler error: {}", e);
                failed();
            }
        }
    });

    // Wait for the server task to complete
    // The server has its own Ctrl-C handler that triggers graceful shutdown
    if let Err(error) = server.await {
        error!("hot.dev: SCHEDULER stopped unexpectedly: {error}");
        failed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    async fn the_wait_ends_with_the_sync_or_with_the_scheduler() {
        let started = Instant::now();
        let (synced, initial_sync) = mpsc::channel(1);
        synced.send(()).await.unwrap();
        wait_for_initial_sync(initial_sync).await;

        let (stopped, initial_sync) = mpsc::channel(1);
        drop(stopped);
        wait_for_initial_sync(initial_sync).await;
        assert!(started.elapsed() < INITIAL_SYNC_TIMEOUT);
    }

    #[tokio::test]
    async fn the_wait_for_a_stuck_scheduler_is_bounded() {
        let started = Instant::now();
        let (_stuck, initial_sync) = mpsc::channel(1);
        wait_for_initial_sync(initial_sync).await;
        assert!(started.elapsed() >= INITIAL_SYNC_TIMEOUT);
    }
}
