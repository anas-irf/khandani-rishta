//! Khandani Rishta API server.
//!
//! Run without arguments to start the server: HTTP and WebSocket handlers, two background job
//! workers and the scheduler, as Tokio tasks of one process (19). Run with `openapi` to print the
//! OpenAPI document and exit (used by CI to keep the API contract up to date).

#![forbid(unsafe_code)]
// Temporary while feature modules land before their callers; removed at integration.
#![allow(dead_code)]

mod audit;
mod auth;
mod config;
mod db;
mod domain;
mod error;
mod extract;
mod jobs;
mod lifecycle;
mod middleware;
mod models;
mod notify;
mod openapi;
mod ratelimit;
mod realtime;
mod reference;
mod routes;
mod sanctions;
mod seed;
mod services;
mod settings;
mod state;
mod telemetry;
#[cfg(test)]
mod test_support;
mod views;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use sqlx::postgres::{PgConnection, PgPoolOptions};
use sqlx::{Connection, PgPool};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::config::Config;
use crate::realtime::hub::close_code;
use crate::state::{AppState, Integrations};

/// How long running jobs may finish after a shutdown signal (19 section 1.7).
const JOB_SHUTDOWN_GRACE: Duration = Duration::from_secs(20);
/// `statement_timeout` for the API's connections (20 section 4).
const STATEMENT_TIMEOUT: &str = "5s";
/// `lock_timeout` while migrating: a migration that waits this long for a table lock (behind the
/// nightly `pg_dump`, for example) fails, and the deploy rolls back, instead of stalling queries.
const MIGRATION_LOCK_TIMEOUT: &str = "10s";

fn main() -> anyhow::Result<()> {
    // Local development reads `.env`; on the servers systemd provides the environment.
    let _ = dotenvy::dotenv();

    if std::env::args().nth(1).as_deref() == Some("openapi") {
        println!("{}", openapi::spec_json()?);
        return Ok(());
    }

    let config = Config::from_env()?;
    let seed_dev = std::env::args().nth(1).as_deref() == Some("seed-dev");

    // Sentry has to start before the async runtime.
    let _sentry = telemetry::init_sentry(&config);
    telemetry::init_tracing(&config);

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start the Tokio runtime")?
        .block_on(async move {
            if seed_dev {
                seed_dev_command(config).await
            } else {
                serve(config).await
            }
        })
}

/// `cargo run -- seed-dev`: fake profiles for local and staging use. Refuses production.
async fn seed_dev_command(config: Config) -> anyhow::Result<()> {
    if config.app_env == config::AppEnv::Production {
        anyhow::bail!("seed-dev refuses to run when APP_ENV=production");
    }
    let db = PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .connect(&config.database_url)
        .await
        .context("failed to connect to PostgreSQL")?;
    run_migrations(&db).await?;
    seed::run(&config, &db).await
}

/// Applies the embedded migrations on a connection taken out of the pool, so the app's 5 s
/// `statement_timeout` (20 section 4) does not cut a migration short and the connection never
/// goes back to the pool with the migration settings.
async fn run_migrations(db: &PgPool) -> anyhow::Result<()> {
    let mut connection = db
        .acquire()
        .await
        .context("failed to connect to PostgreSQL")?
        .detach();
    let migrated = migrate(&mut connection).await;
    // A clean goodbye to the server; failing to say it changes nothing.
    let _ = connection.close().await;
    migrated
}

/// Migrates over `connection`. Migrations this binary does not know are accepted: after a deploy
/// that migrated and then failed its readiness check, the previous release must still start
/// against the newer schema. That holds only while every migration keeps working with the
/// previous release (docs/ci-cd.md, "Database migrations").
async fn migrate(connection: &mut PgConnection) -> anyhow::Result<()> {
    sqlx::Executor::execute(&mut *connection, "SET statement_timeout = 0")
        .await
        .context("failed to prepare the migration connection")?;
    sqlx::Executor::execute(
        &mut *connection,
        sqlx::AssertSqlSafe(format!("SET lock_timeout = '{MIGRATION_LOCK_TIMEOUT}'")),
    )
    .await
    .context("failed to prepare the migration connection")?;
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator
        .run(&mut *connection)
        .await
        .context("failed to run database migrations")
}

async fn serve(config: Config) -> anyhow::Result<()> {
    let db = PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::Executor::execute(
                    &mut *connection,
                    sqlx::AssertSqlSafe(format!("SET statement_timeout = '{STATEMENT_TIMEOUT}'")),
                )
                .await?;
                Ok(())
            })
        })
        .connect(&config.database_url)
        .await
        .context("failed to connect to PostgreSQL")?;

    run_migrations(&db).await?;

    let bind_addr = config.bind_addr;
    let app_env = config.app_env;
    let integrations = Integrations::from_config(&config);
    let state = AppState::new(config, db.clone(), integrations)
        .await
        .context("failed to load reference data")?;

    // Signing keys: loaded now (a failure does not stop the API) and every hour after.
    if let Err(error) = state.jwks.refresh().await {
        tracing::warn!(%error, "could not load Clerk signing keys; will retry on demand");
    }
    auth::jwks::spawn_refresher(state.jwks.clone());
    reference::spawn_reloader(state.reference.clone());

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let workers = jobs::worker::spawn(&state, &shutdown_rx);
    let queue = state.jobs.clone();
    let scheduler = jobs::scheduler::spawn(db, move || queue.wake(), &shutdown_rx);

    let app = routes::app(state.clone());
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to listen on {bind_addr}"))?;
    tracing::info!(%bind_addr, %app_env, "API listening");

    let hub = state.hub.clone();
    let served = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        // Sockets close with 1001 so clients reconnect after the deploy (19 section 4.7).
        hub.close_all(close_code::GOING_AWAY);
    })
    .await
    .context("server stopped with an error");

    // Stop claiming jobs and let running ones finish for up to 20 seconds.
    let _ = shutdown_tx.send(true);
    let _ = scheduler.await;
    let all_workers = futures_util::future::join_all(workers);
    if tokio::time::timeout(JOB_SHUTDOWN_GRACE, all_workers)
        .await
        .is_err()
    {
        tracing::warn!(
            "jobs still running at shutdown were abandoned; they are recovered on restart"
        );
    }
    served
}

/// Resolves on Ctrl+C or, on Linux, on the SIGTERM that systemd sends when stopping the service.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for Ctrl+C");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to listen for SIGTERM")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use sqlx::PgPool;

    use super::migrate;

    /// Records a migration that only a newer release has, as a failed deploy leaves behind.
    async fn add_unknown_migration(db: &PgPool) {
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (99999, 'from a newer release', true, decode('00', 'hex'), 0)",
        )
        .execute(db)
        .await
        .unwrap();
    }

    /// Makes migration 0014 pending again, so a test sees migrations really run. It is safe to
    /// repeat: it only replaces the placeholder support address.
    async fn make_0014_pending(db: &PgPool) {
        sqlx::query(
            "UPDATE app_settings SET value = '\"support@<domain>\"' WHERE key = 'support.email'",
        )
        .execute(db)
        .await
        .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 14")
            .execute(db)
            .await
            .unwrap();
    }

    async fn support_email(db: &PgPool) -> String {
        sqlx::query_scalar("SELECT value #>> '{}' FROM app_settings WHERE key = 'support.email'")
            .fetch_one(db)
            .await
            .unwrap()
    }

    /// The rollback case: the previous release starts against a schema one migration ahead, and
    /// still applies its own pending migrations.
    #[sqlx::test]
    async fn starts_against_a_newer_schema(db: PgPool) {
        add_unknown_migration(&db).await;
        make_0014_pending(&db).await;
        let mut connection = db.acquire().await.unwrap();

        // sqlx's default refuses the unknown migration, which is what made a rollback crash-loop.
        let strict = sqlx::migrate!("./migrations");
        assert!(strict.run(&mut *connection).await.is_err());

        migrate(&mut connection).await.unwrap();
        assert_eq!(support_email(&db).await, "support@khandanirishta.app");
        let recorded: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 14 AND success)",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(recorded, "0014 ran again and was recorded");
    }

    /// A migration stuck behind a lock (the nightly `pg_dump`, an open admin session) gives up
    /// after the lock timeout, so the deploy rolls back instead of stalling the site.
    #[sqlx::test]
    async fn a_migration_waiting_for_a_lock_gives_up(db: PgPool) {
        make_0014_pending(&db).await;
        let mut holder = db.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM app_settings WHERE key = 'support.email' FOR UPDATE")
            .execute(&mut *holder)
            .await
            .unwrap();
        let mut connection = db.acquire().await.unwrap();

        let started = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(30), migrate(&mut connection))
            .await
            .expect("the migration gives up by itself");
        let error = outcome.expect_err("the row is locked");
        assert!(format!("{error:#}").contains("lock timeout"), "{error:#}");
        assert!(
            started.elapsed() >= Duration::from_secs(9),
            "it waited first"
        );
        holder.rollback().await.unwrap();
    }

    /// Migrations run without the app's statement timeout and with a bounded lock wait.
    #[sqlx::test]
    async fn lifts_the_statement_timeout_while_migrating(db: PgPool) {
        let mut connection = db.acquire().await.unwrap();
        sqlx::query("SET statement_timeout = '5s'")
            .execute(&mut *connection)
            .await
            .unwrap();

        migrate(&mut connection).await.unwrap();

        let statement: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        let lock: String = sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        assert_eq!(statement, "0");
        assert_eq!(lock, "10s");
    }
}
