-- 0015_job_indexes.sql
-- Indexes for the queries that scanned the whole jobs table (specs/04-database-schema.md
-- section 11). Only adds indexes, so the release before this one keeps working against it.
-- Never edit after merge; add a new migration.

-- Jobs with a key in any status (jobs_dedupe_idx holds only queued ones): the scheduler's
-- "already ran" check (specs/19-jobs-and-realtime.md section 3.2) and the superseded check
-- when a job goes back to the queue (section 1.5).
CREATE INDEX jobs_key_idx ON jobs (kind, dedupe_key) WHERE dedupe_key IS NOT NULL;

-- Finished jobs, for the retention deletes of cleanup_old_rows (specs/04 section 12).
CREATE INDEX jobs_finished_idx ON jobs (status, finished_at) WHERE status IN ('succeeded', 'dead');

-- Emails actually sent, for the daily email budget and the "already sent" checks of send_email
-- (specs/14-notifications.md section 5.2): at most about 95 a day, kept 7 days.
CREATE INDEX jobs_emails_sent_idx ON jobs (finished_at)
    WHERE kind = 'send_email' AND status = 'succeeded' AND last_error IS NULL;
