//! The job worker loop (19 sections 1.3 to 1.7).

use std::time::Duration;

use sqlx::PgPool;
use time::OffsetDateTime;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::Instrument;
use uuid::Uuid;

use crate::jobs::{self, ClaimedJob, JobOutcome, kind_spec};
use crate::state::AppState;

/// Worker tasks per process (19 section 1.4).
pub const WORKER_COUNT: usize = 2;
/// How long an idle worker waits before looking again without a wake-up.
const IDLE_WAIT: Duration = Duration::from_secs(2);
/// Longest `last_error` kept.
const MAX_ERROR_LEN: usize = 2000;
/// The `last_error` of a job finished because another queued job holds its key (19 section 1.5).
pub const SUPERSEDED: &str = "superseded by a queued job";

/// Claims the next due job (19 section 1.3).
pub async fn claim(db: &PgPool) -> sqlx::Result<Option<ClaimedJob>> {
    sqlx::query_as(
        "WITH next AS (
             SELECT id FROM jobs
             WHERE status = 'queued' AND run_at <= now()
             ORDER BY run_at, id
             LIMIT 1
             FOR UPDATE SKIP LOCKED
         )
         UPDATE jobs j
         SET status = 'running', locked_at = now(), attempts = j.attempts + 1
         FROM next
         WHERE j.id = next.id
         RETURNING j.id, j.kind, j.payload, j.attempts, j.max_attempts",
    )
    .fetch_optional(db)
    .await
}

/// Backoff after a failure: `30 s * 4^n`, capped at one hour, where `n` is the number of
/// failures before this one (19 section 1.5).
pub fn backoff(failures_before: i16) -> Duration {
    let exponent = u32::try_from(failures_before.clamp(0, 10)).unwrap_or(0);
    let seconds = 30_u64.saturating_mul(4_u64.saturating_pow(exponent));
    Duration::from_secs(seconds.min(3600))
}

fn truncate(text: &str) -> String {
    text.chars().take(MAX_ERROR_LEN).collect()
}

async fn mark_succeeded(db: &PgPool, id: Uuid, note: Option<String>) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE jobs SET status = 'succeeded', finished_at = now(), locked_at = NULL, last_error = $2
         WHERE id = $1",
    )
    .bind(id)
    .bind(note)
    .execute(db)
    .await?;
    Ok(())
}

// A running job goes back to `queued` only while no other queued job holds its
// `(kind, dedupe_key)`, because `jobs_dedupe_idx` allows one. Otherwise it finishes as
// superseded and the queued job does the work (19 section 1.5). The check and the update are
// one statement; the check is a `MATERIALIZED` CTE so it runs once, not once per `CASE`. A twin
// enqueued while that statement runs can still make it fail on the index; the job then stays
// `running` and the stuck job recovery (19 section 1.6) settles it.

/// Puts a job that postponed itself back in the queue at `run_at` without counting the attempt,
/// or finishes it as superseded.
async fn mark_postponed(db: &PgPool, job: &ClaimedJob, run_at: OffsetDateTime) -> sqlx::Result<()> {
    let superseded: Option<bool> = sqlx::query_scalar(
        "WITH job AS MATERIALIZED (
             SELECT j.id,
                    EXISTS (SELECT 1 FROM jobs q
                            WHERE q.kind = j.kind AND q.dedupe_key = j.dedupe_key
                              AND q.status = 'queued' AND q.id <> j.id) AS superseded
             FROM jobs j
             WHERE j.id = $1
         )
         UPDATE jobs j
         SET status      = CASE WHEN job.superseded THEN 'succeeded' ELSE 'queued' END,
             finished_at = CASE WHEN job.superseded THEN now() END,
             locked_at   = NULL,
             last_error  = CASE WHEN job.superseded THEN $3 ELSE j.last_error END,
             run_at      = CASE WHEN job.superseded THEN j.run_at ELSE $2 END,
             attempts    = GREATEST(j.attempts - 1, 0)
         FROM job
         WHERE j.id = job.id
         RETURNING job.superseded",
    )
    .bind(job.id)
    .bind(run_at)
    .bind(SUPERSEDED)
    .fetch_optional(db)
    .await?;
    if superseded == Some(true) {
        tracing::info!(job_id = %job.id, kind = %job.kind, "job postponed, superseded by a queued job");
    }
    Ok(())
}

async fn mark_failed(db: &PgPool, job: &ClaimedJob, error: &str) -> sqlx::Result<()> {
    let error = truncate(error);
    if job.attempts >= job.max_attempts {
        sqlx::query(
            "UPDATE jobs SET status = 'dead', finished_at = now(), locked_at = NULL, last_error = $2
             WHERE id = $1",
        )
        .bind(job.id)
        .bind(&error)
        .execute(db)
        .await?;
        // An ERROR event becomes a Sentry issue (19 section 1.5).
        tracing::error!(job_id = %job.id, kind = %job.kind, last_error = %error, "job is dead");
        return Ok(());
    }
    // Attempts are left: back to the queue after the backoff, unless superseded.
    let delay = backoff(job.attempts - 1);
    let superseded: Option<bool> = sqlx::query_scalar(
        "WITH job AS MATERIALIZED (
             SELECT j.id,
                    EXISTS (SELECT 1 FROM jobs q
                            WHERE q.kind = j.kind AND q.dedupe_key = j.dedupe_key
                              AND q.status = 'queued' AND q.id <> j.id) AS superseded
             FROM jobs j
             WHERE j.id = $1
         )
         UPDATE jobs j
         SET status      = CASE WHEN job.superseded THEN 'succeeded' ELSE 'queued' END,
             finished_at = CASE WHEN job.superseded THEN now() END,
             locked_at   = NULL,
             last_error  = CASE WHEN job.superseded THEN $4 ELSE $2 END,
             run_at      = CASE WHEN job.superseded THEN j.run_at
                                ELSE now() + make_interval(secs => $3) END
         FROM job
         WHERE j.id = job.id
         RETURNING job.superseded",
    )
    .bind(job.id)
    .bind(&error)
    .bind(delay.as_secs_f64())
    .bind(SUPERSEDED)
    .fetch_optional(db)
    .await?;
    if superseded == Some(true) {
        tracing::warn!(job_id = %job.id, kind = %job.kind, attempt = job.attempts, "job failed, superseded by a queued job");
    } else {
        tracing::warn!(job_id = %job.id, kind = %job.kind, attempt = job.attempts, "job failed, will retry");
    }
    Ok(())
}

/// Runs one claimed job to completion and records the result. Panics and timeouts count as
/// failures; an unknown kind is dead at once.
pub async fn execute(state: &AppState, mut job: ClaimedJob) -> sqlx::Result<()> {
    let Some(spec) = kind_spec(&job.kind) else {
        job.attempts = job.max_attempts;
        return mark_failed(&state.db, &job, &format!("unknown job kind {:?}", job.kind)).await;
    };
    let span =
        tracing::info_span!("job", job_id = %job.id, kind = %job.kind, attempt = job.attempts);
    let task_state = state.clone();
    let task_job = job.clone();
    let handle = tokio::spawn(
        async move { tokio::time::timeout(spec.timeout, jobs::run(&task_state, &task_job)).await }
            .instrument(span),
    );
    match handle.await {
        Ok(Ok(Ok(JobOutcome::Done))) => mark_succeeded(&state.db, job.id, None).await,
        Ok(Ok(Ok(JobOutcome::Skipped(reason)))) => {
            mark_succeeded(&state.db, job.id, Some(format!("skipped:{reason}"))).await
        }
        Ok(Ok(Ok(JobOutcome::Postpone(run_at)))) => mark_postponed(&state.db, &job, run_at).await,
        Ok(Ok(Err(error))) => mark_failed(&state.db, &job, &format!("{error:#}")).await,
        Ok(Err(_elapsed)) => mark_failed(&state.db, &job, "timed out").await,
        Err(join_error) => mark_failed(&state.db, &job, &format!("panicked: {join_error}")).await,
    }
}

/// Claims and runs jobs until no due job is left. Used by tests and by the worker loop.
pub async fn drain(state: &AppState) -> sqlx::Result<usize> {
    let mut ran = 0;
    while let Some(job) = claim(&state.db).await? {
        execute(state, job).await?;
        ran += 1;
    }
    Ok(ran)
}

/// Starts the worker tasks. They stop claiming when `shutdown` turns true; running jobs
/// finish (the caller waits at most 20 seconds, 19 section 1.7).
pub fn spawn(state: &AppState, shutdown: &watch::Receiver<bool>) -> Vec<JoinHandle<()>> {
    (0..WORKER_COUNT)
        .map(|_| {
            let state = state.clone();
            let mut shutdown = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    if *shutdown.borrow() {
                        break;
                    }
                    match claim(&state.db).await {
                        Ok(Some(job)) => {
                            if let Err(error) = execute(&state, job).await {
                                tracing::error!(%error, "could not record a job result");
                            }
                        }
                        Ok(None) => {
                            tokio::select! {
                                () = state.jobs.woken() => {}
                                () = tokio::time::sleep(IDLE_WAIT) => {}
                                _ = shutdown.changed() => {}
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not claim a job");
                            tokio::time::sleep(IDLE_WAIT).await;
                        }
                    }
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_by_four_and_caps_at_an_hour() {
        assert_eq!(backoff(0), Duration::from_secs(30));
        assert_eq!(backoff(1), Duration::from_mins(2));
        assert_eq!(backoff(2), Duration::from_mins(8));
        assert_eq!(backoff(3), Duration::from_mins(32));
        assert_eq!(backoff(4), Duration::from_hours(1));
        assert_eq!(backoff(9), Duration::from_hours(1));
    }

    mod db {
        use serde_json::json;
        use sqlx::PgPool;
        use uuid::Uuid;

        use crate::jobs::{ClaimedJob, NewJob, enqueue, worker};
        use crate::test_support::TestApp;

        #[derive(Debug, PartialEq, sqlx::FromRow)]
        struct Row {
            status: String,
            attempts: i16,
            last_error: Option<String>,
            due_in_seconds: f64,
        }

        async fn row(app: &TestApp) -> Row {
            sqlx::query_as(
                "SELECT status, attempts, last_error,
                        EXTRACT(EPOCH FROM run_at - now())::float8 AS due_in_seconds
                 FROM jobs",
            )
            .fetch_one(app.db())
            .await
            .unwrap()
        }

        async fn make_due(app: &TestApp) {
            sqlx::query("UPDATE jobs SET run_at = now()")
                .execute(app.db())
                .await
                .unwrap();
        }

        /// `(status, attempts, last_error, finished, locked)` of one job.
        async fn state_of(app: &TestApp, id: Uuid) -> (String, i16, Option<String>, bool, bool) {
            sqlx::query_as(
                "SELECT status, attempts, last_error, finished_at IS NOT NULL, locked_at IS NOT NULL
                 FROM jobs WHERE id = $1",
            )
            .bind(id)
            .fetch_one(app.db())
            .await
            .unwrap()
        }

        /// The id of the queued job of a key.
        async fn queued_id(app: &TestApp, key: &str) -> Uuid {
            sqlx::query_scalar("SELECT id FROM jobs WHERE dedupe_key = $1 AND status = 'queued'")
                .bind(key)
                .fetch_one(app.db())
                .await
                .unwrap()
        }

        /// A job of `key` claimed by a worker, and a twin with the same key enqueued while it
        /// runs, as when the event that queues it happens again.
        async fn running_with_twin(app: &TestApp, key: &str, max_attempts: i16) -> ClaimedJob {
            let mut job =
                NewJob::new("delete_clerk_user", json!({ "clerk_user_id": key })).dedupe(key);
            job.max_attempts = max_attempts;
            enqueue(app.db(), job.clone()).await.unwrap();
            let running = worker::claim(app.db()).await.unwrap().unwrap();
            assert!(
                enqueue(app.db(), job).await.unwrap(),
                "only a queued job holds the key"
            );
            running
        }

        /// A failed job does not go back to the queue next to its twin, which `jobs_dedupe_idx`
        /// forbids: it is superseded and the twin does the work (19 section 1.5).
        #[sqlx::test]
        async fn a_failed_job_with_a_queued_twin_is_superseded(db: PgPool) {
            let app = TestApp::new(db).await;
            *app.clerk.down.lock().unwrap() = true;
            let running = running_with_twin(&app, "user_1", 8).await;
            let twin = queued_id(&app, "user_1").await;

            worker::execute(&app.state, running.clone()).await.unwrap();

            assert_eq!(
                state_of(&app, running.id).await,
                (
                    "succeeded".to_owned(),
                    1,
                    Some(worker::SUPERSEDED.to_owned()),
                    true,
                    false
                )
            );
            assert_eq!(
                state_of(&app, twin).await,
                ("queued".to_owned(), 0, None, false, false)
            );

            // The twin runs and fails like any other job: back to the queue with a backoff.
            app.drain_jobs().await;
            let (status, attempts, last_error, ..) = state_of(&app, twin).await;
            assert_eq!((status.as_str(), attempts), ("queued", 1));
            assert!(last_error.unwrap().contains("clerk is down"));
        }

        /// On its last attempt a failed job is still `dead`, twin or not.
        #[sqlx::test]
        async fn a_job_on_its_last_attempt_dies_even_with_a_queued_twin(db: PgPool) {
            let app = TestApp::new(db).await;
            *app.clerk.down.lock().unwrap() = true;
            let running = running_with_twin(&app, "user_2", 1).await;

            worker::execute(&app.state, running.clone()).await.unwrap();

            let (status, attempts, last_error, finished, locked) = state_of(&app, running.id).await;
            assert_eq!(
                (status.as_str(), attempts, finished, locked),
                ("dead", 1, true, false)
            );
            assert!(last_error.unwrap().contains("clerk is down"));
            let twin = queued_id(&app, "user_2").await;
            assert_eq!(state_of(&app, twin).await.0, "queued");
        }

        #[sqlx::test]
        async fn a_job_runs_once(db: PgPool) {
            let app = TestApp::new(db).await;
            let job = NewJob::new("delete_clerk_user", json!({ "clerk_user_id": "user_1" }));
            enqueue(app.db(), job).await.unwrap();
            assert_eq!(app.drain_jobs().await, 1);
            assert_eq!(app.drain_jobs().await, 0);
            let row = row(&app).await;
            assert_eq!((row.status.as_str(), row.attempts), ("succeeded", 1));
            assert_eq!(app.clerk.calls(), vec!["delete_user:user_1"]);
        }

        #[sqlx::test]
        async fn failures_retry_with_backoff_then_die(db: PgPool) {
            let app = TestApp::new(db).await;
            *app.clerk.down.lock().unwrap() = true;
            let mut job = NewJob::new("delete_clerk_user", json!({ "clerk_user_id": "user_1" }));
            job.max_attempts = 3;
            enqueue(app.db(), job).await.unwrap();

            app.drain_jobs().await;
            let first = row(&app).await;
            assert_eq!((first.status.as_str(), first.attempts), ("queued", 1));
            assert!(
                (25.0..=31.0).contains(&first.due_in_seconds),
                "30 s backoff"
            );
            assert!(first.last_error.unwrap().contains("clerk is down"));

            make_due(&app).await;
            app.drain_jobs().await;
            let second = row(&app).await;
            assert_eq!(second.attempts, 2);
            assert!(
                (115.0..=121.0).contains(&second.due_in_seconds),
                "2 min backoff"
            );

            make_due(&app).await;
            app.drain_jobs().await;
            let last = row(&app).await;
            assert_eq!((last.status.as_str(), last.attempts), ("dead", 3));
        }

        #[sqlx::test]
        async fn unknown_kinds_die_at_once_and_bad_payloads_fail(db: PgPool) {
            let app = TestApp::new(db).await;
            sqlx::query("INSERT INTO jobs (kind, payload) VALUES ('no_such_kind', '{}')")
                .execute(app.db())
                .await
                .unwrap();
            let job = worker::claim(app.db()).await.unwrap().unwrap();
            worker::execute(&app.state, job).await.unwrap();
            assert_eq!(row(&app).await.status, "dead");

            sqlx::query("DELETE FROM jobs")
                .execute(app.db())
                .await
                .unwrap();
            enqueue(
                app.db(),
                NewJob::new("delete_clerk_user", json!({ "wrong": 1 })),
            )
            .await
            .unwrap();
            app.drain_jobs().await;
            let row = row(&app).await;
            assert_eq!(row.status, "queued");
            assert!(
                row.last_error
                    .unwrap()
                    .contains("invalid delete_clerk_user payload")
            );
        }
    }
}
