//! Retention for finished jobs and their logs.
//!
//! Every index pass leaves a `jobs` row and a handful of `job_logs` rows, so
//! without a limit the database grows with history rather than knowledge.
//! An hourly sweep deletes finished jobs past the age set in
//! [`JobHistoryConfig`], together with their logs, checkpoints and per-job
//! token totals.
//!
//! What the sweep never deletes, whatever its age:
//! - a job that has not finished (pending, running, retry, paused);
//! - the newest completed, failed and cancelled job of each type in each
//!   project. The index health verdict, "last indexed at" and the last heal
//!   are all read from those rows, so removing them would change what a quiet
//!   project reports about itself;
//! - a pull request analysis that finished while an older one of the same
//!   project is still unfinished: the older one looks for it before saving, so
//!   that it does not overwrite newer results (`has_newer_full_pr_analysis_job`).

use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

use super::{BackgroundWriteGate, DbPool, JobStatus};
use crate::config::JobHistoryConfig;
use crate::{Error, Result};

/// Wait after startup, so the first sweep does not compete with resumed jobs.
const FIRST_SWEEP_DELAY: StdDuration = StdDuration::from_secs(5 * 60);

const SWEEP_INTERVAL: StdDuration = StdDuration::from_secs(60 * 60);

/// Finished jobs read, and at most deleted, per step.
const JOBS_PER_PAGE: i64 = 100;

/// Rows of a job deleted per statement. One long job can own a hundred
/// thousand log lines, and SQLite holds its only write lock for as long as a
/// statement runs.
const ROWS_PER_DELETE: u64 = 1_000;

/// Pause after each delete, so indexing and requests get the write lock.
const PAUSE_BETWEEN_DELETES: StdDuration = StdDuration::from_millis(50);

/// Tables holding a job's own rows. They would go with the job through
/// `ON DELETE CASCADE`, but in one statement however many there are.
const JOB_ROW_TABLES: [&str; 2] = ["job_logs", "job_item_checkpoints"];

/// What one sweep deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrunedJobHistory {
    pub jobs: u64,
    pub log_lines: u64,
}

/// One finished job past its age: id, completed_at, rowid, and whether it may
/// be deleted.
type FinishedJobRow = (String, String, i64, i64);

/// Finished jobs of one status past the cutoff, oldest first, after a cursor.
/// Kept rows are returned too, so that the cursor moves past them.
const FINISHED_JOBS_PAGE: &str = r#"
    SELECT job.id, job.completed_at, job.rowid,
           (
               job.project_id IS NULL
               OR EXISTS (
                   SELECT 1 FROM jobs AS newer
                   WHERE newer.project_id = job.project_id
                     AND newer.status = job.status
                     AND newer.completed_at >= job.completed_at
                     AND newer.type = job.type
                     AND (newer.completed_at > job.completed_at OR newer.rowid > job.rowid)
               )
           )
           AND NOT (
               job.type = 'analyze_pull_request'
               AND EXISTS (
                   SELECT 1 FROM jobs AS older
                   WHERE older.project_id = job.project_id
                     AND older.status IN ('pending', 'running', 'retry', 'paused')
                     AND older.type = job.type
                     AND older.rowid < job.rowid
               )
           ) AS removable
    FROM jobs AS job
    WHERE job.status = ?
      AND job.completed_at < ?
      AND job.completed_at >= ?
      AND (job.completed_at > ? OR job.rowid > ?)
    ORDER BY job.completed_at, job.rowid
    LIMIT ?
"#;

/// Start the hourly sweep. Does nothing when both ages are off.
///
/// The task needs no shutdown signal: every statement commits on its own, and
/// a sweep cut short carries on at the next one.
pub fn start_job_history_cleanup(
    pool: DbPool,
    gate: BackgroundWriteGate,
    policy: JobHistoryConfig,
) {
    if policy.is_off() {
        info!("Job history cleanup is off; finished jobs and their logs are kept");
        return;
    }
    info!(
        completed_days = ?policy.retention_days,
        failed_days = ?policy.failed_retention_days,
        first_sweep_secs = FIRST_SWEEP_DELAY.as_secs(),
        "Job history cleanup is on; older finished jobs and their logs will be deleted (None = kept)"
    );
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_SWEEP_DELAY).await;
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match prune_job_history(&pool, &gate, &policy, Utc::now()).await {
                Ok(pruned) if pruned == PrunedJobHistory::default() => {
                    debug!("Job history cleanup found nothing to delete");
                }
                Ok(pruned) => info!(
                    jobs = pruned.jobs,
                    log_lines = pruned.log_lines,
                    "Deleted old job history"
                ),
                Err(error) => warn!(%error, "Job history cleanup stopped; the next sweep retries"),
            }
        }
    });
}

/// Delete finished jobs older than the policy allows at `now`.
pub async fn prune_job_history(
    pool: &DbPool,
    gate: &BackgroundWriteGate,
    policy: &JobHistoryConfig,
    now: DateTime<Utc>,
) -> Result<PrunedJobHistory> {
    let mut pruned = PrunedJobHistory::default();
    for (status, days) in [
        (JobStatus::Completed, policy.retention_days),
        (JobStatus::Cancelled, policy.retention_days),
        (JobStatus::Failed, policy.failed_retention_days),
    ] {
        if let Some(cutoff) = days.and_then(|days| retention_cutoff(now, days)) {
            prune_status(pool, gate, status, &cutoff, &mut pruned).await?;
        }
    }
    Ok(pruned)
}

/// The cutoff in the format SQLite's `datetime('now')` writes. `None` when the
/// age reaches further back than a date can, which means nothing is that old.
fn retention_cutoff(now: DateTime<Utc>, days: u32) -> Option<String> {
    now.checked_sub_signed(Duration::days(i64::from(days)))
        .map(|cutoff| cutoff.format("%Y-%m-%d %H:%M:%S").to_string())
}

async fn prune_status(
    pool: &DbPool,
    gate: &BackgroundWriteGate,
    status: JobStatus,
    cutoff: &str,
    pruned: &mut PrunedJobHistory,
) -> Result<()> {
    let mut after_time = String::new();
    let mut after_row = 0_i64;
    loop {
        let page: Vec<FinishedJobRow> = sqlx::query_as(FINISHED_JOBS_PAGE)
            .bind(status.as_str())
            .bind(cutoff)
            .bind(&after_time)
            .bind(&after_time)
            .bind(after_row)
            .bind(JOBS_PER_PAGE)
            .fetch_all(pool)
            .await?;
        let Some((_, completed_at, row, _)) = page.last() else {
            return Ok(());
        };
        after_time = completed_at.clone();
        after_row = *row;

        let ids: Vec<&str> = page
            .iter()
            .filter(|(_, _, _, removable)| *removable != 0)
            .map(|(id, _, _, _)| id.as_str())
            .collect();
        if !ids.is_empty() {
            delete_jobs(pool, gate, &ids, pruned).await?;
        }
    }
}

/// Delete these finished jobs, their own rows first and in bounded steps.
async fn delete_jobs(
    pool: &DbPool,
    gate: &BackgroundWriteGate,
    ids: &[&str],
    pruned: &mut PrunedJobHistory,
) -> Result<()> {
    let placeholders = vec!["?"; ids.len()].join(", ");
    for table in JOB_ROW_TABLES {
        // By rowid, not id: databases created from schema.sql hold log lines
        // whose text `id` is NULL, and `id IN (...)` never matches those.
        let sql = format!(
            "DELETE FROM {table} WHERE rowid IN (
                 SELECT rowid FROM {table} WHERE job_id IN ({placeholders}) LIMIT {ROWS_PER_DELETE}
             )"
        );
        loop {
            let deleted = delete_step(pool, gate, &sql, ids).await?;
            if table == "job_logs" {
                pruned.log_lines += deleted;
            }
            if deleted < ROWS_PER_DELETE {
                break;
            }
        }
    }

    let sql = format!(
        "DELETE FROM jobs WHERE id IN ({placeholders}) \
         AND status IN ('completed', 'cancelled', 'failed')"
    );
    pruned.jobs += delete_step(pool, gate, &sql, ids).await?;
    Ok(())
}

/// Run one delete behind the background write gate, then pause.
async fn delete_step(
    pool: &DbPool,
    gate: &BackgroundWriteGate,
    sql: &str,
    ids: &[&str],
) -> Result<u64> {
    let deleted = {
        let full = || Error::Internal("background write queue is full".to_string());
        let slot = gate.try_reserve_queued().ok_or_else(full)?;
        let _permit = slot.acquire().await.ok_or_else(full)?;
        let mut query = sqlx::query(sql);
        for id in ids {
            query = query.bind(*id);
        }
        query.execute(pool).await?.rows_affected()
    };
    tokio::time::sleep(PAUSE_BETWEEN_DELETES).await;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        create_job_log, get_latest_project_job_of_type, has_newer_full_pr_analysis_job, init_pool,
        list_job_logs, migrate, CreateJobLog, JobType, LogLevel,
    };

    const POLICY: JobHistoryConfig = JobHistoryConfig {
        retention_days: Some(14),
        failed_retention_days: Some(30),
    };

    async fn setup() -> DbPool {
        let pool = init_pool(":memory:").await.unwrap();
        migrate(&pool).await.unwrap();
        for project in ["project-a", "project-b"] {
            sqlx::query(
                "INSERT INTO projects (id, slug, name, provider, root_path) \
                 VALUES (?, ?, ?, 'local', ?)",
            )
            .bind(project)
            .bind(project)
            .bind(project)
            .bind(format!("/tmp/{project}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    /// Insert a job that finished `days_ago` days before now.
    async fn finished(
        pool: &DbPool,
        id: &str,
        project: Option<&str>,
        job_type: &str,
        status: &str,
        days_ago: i64,
    ) {
        sqlx::query(
            "INSERT INTO jobs (id, project_id, type, status, created_at, completed_at) \
             VALUES (?, ?, ?, ?, datetime('now', '-' || ? || ' days'), \
                     datetime('now', '-' || ? || ' days'))",
        )
        .bind(id)
        .bind(project)
        .bind(job_type)
        .bind(status)
        .bind(days_ago)
        .bind(days_ago)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn unfinished(pool: &DbPool, id: &str, job_type: &str, status: &str, days_ago: i64) {
        sqlx::query(
            "INSERT INTO jobs (id, project_id, type, status, created_at) \
             VALUES (?, 'project-a', ?, ?, datetime('now', '-' || ? || ' days'))",
        )
        .bind(id)
        .bind(job_type)
        .bind(status)
        .bind(days_ago)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn log_line(pool: &DbPool, job_id: &str, message: &str) {
        create_job_log(
            pool,
            CreateJobLog {
                job_id: job_id.to_string(),
                level: LogLevel::Info,
                message: message.to_string(),
                metadata: None,
            },
        )
        .await
        .unwrap();
    }

    async fn count(pool: &DbPool, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn remaining(pool: &DbPool) -> Vec<String> {
        sqlx::query_scalar("SELECT id FROM jobs ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn prune(pool: &DbPool, policy: &JobHistoryConfig) -> PrunedJobHistory {
        prune_job_history(pool, &BackgroundWriteGate::default(), policy, Utc::now())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn deletes_finished_jobs_past_their_age_and_keeps_failed_ones_longer() {
        let pool = setup().await;
        let a = Some("project-a");
        for (id, status, days_ago) in [
            ("completed-1", "completed", 1),
            ("completed-13", "completed", 13),
            ("completed-15", "completed", 15),
            ("cancelled-1", "cancelled", 1),
            ("cancelled-15", "cancelled", 15),
            ("failed-1", "failed", 1),
            ("failed-29", "failed", 29),
            ("failed-31", "failed", 31),
        ] {
            finished(&pool, id, a, "reindex_repo", status, days_ago).await;
        }

        let pruned = prune(&pool, &POLICY).await;

        assert_eq!(pruned.jobs, 3);
        assert_eq!(
            remaining(&pool).await,
            [
                "cancelled-1",
                "completed-1",
                "completed-13",
                "failed-1",
                "failed-29"
            ]
        );
    }

    #[tokio::test]
    async fn never_deletes_an_unfinished_job() {
        let pool = setup().await;
        for status in ["pending", "running", "retry", "paused"] {
            unfinished(&pool, status, "reindex_repo", status, 400).await;
        }
        // A finished job without a finish time has no age to judge.
        finished(
            &pool,
            "undated",
            Some("project-a"),
            "index_repo",
            "completed",
            400,
        )
        .await;
        sqlx::query("UPDATE jobs SET completed_at = NULL WHERE id = 'undated'")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(prune(&pool, &POLICY).await, PrunedJobHistory::default());
        assert_eq!(count(&pool, "jobs").await, 5);
    }

    #[tokio::test]
    async fn keeps_the_newest_job_of_each_project_type_and_status() {
        let pool = setup().await;
        let (a, b) = (Some("project-a"), Some("project-b"));
        finished(&pool, "a-completed-old", a, "reindex_repo", "completed", 90).await;
        finished(&pool, "a-completed-new", a, "reindex_repo", "completed", 80).await;
        finished(&pool, "a-failed-old", a, "reindex_repo", "failed", 70).await;
        finished(&pool, "a-failed-new", a, "reindex_repo", "failed", 60).await;
        finished(&pool, "a-heal", a, "heal_embeddings", "completed", 85).await;
        finished(&pool, "b-completed", b, "reindex_repo", "completed", 95).await;
        // No project reports on these, so none is kept.
        finished(&pool, "no-project", None, "custom", "completed", 90).await;

        prune(&pool, &POLICY).await;

        assert_eq!(
            remaining(&pool).await,
            ["a-completed-new", "a-failed-new", "a-heal", "b-completed"]
        );
        // The health report judges a project by this row.
        let latest = get_latest_project_job_of_type(&pool, "project-a", JobType::ReindexRepo)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, "a-failed-new");
    }

    /// Cancelling a project's queue stamps every job with the same second.
    #[tokio::test]
    async fn keeps_only_one_of_the_jobs_that_finished_in_the_same_second() {
        let pool = setup().await;
        for index in 0..5 {
            finished(
                &pool,
                &format!("cancelled-{index}"),
                Some("project-a"),
                "analyze_pull_request",
                "cancelled",
                90,
            )
            .await;
        }
        sqlx::query("UPDATE jobs SET completed_at = '2020-01-01 00:00:00'")
            .execute(&pool)
            .await
            .unwrap();

        prune(&pool, &POLICY).await;

        assert_eq!(remaining(&pool).await, ["cancelled-4"]);
    }

    #[tokio::test]
    async fn takes_only_the_deleted_jobs_own_rows() {
        let pool = setup().await;
        let a = Some("project-a");
        finished(&pool, "old", a, "reindex_repo", "completed", 20).await;
        finished(&pool, "new", a, "reindex_repo", "completed", 1).await;
        for job_id in ["old", "new"] {
            log_line(&pool, job_id, "first").await;
            log_line(&pool, job_id, "second").await;
            sqlx::query(
                "INSERT INTO job_item_checkpoints (job_id, item_kind, item_key, input_hash) \
                 VALUES (?, 'file', 'src/main.rs', 'hash')",
            )
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO job_token_usage_totals (job_id, project_id, operation_kind) \
                 VALUES (?, 'project-a', 'indexing')",
            )
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO project_token_usage_events (
                     project_id, usage_kind, operation_kind, job_id, input_tokens,
                     output_tokens, total_tokens, estimated, recorded_at
                 ) VALUES ('project-a', 'llm', 'indexing', ?, 1, 1, 2, 0, 0)",
            )
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        }

        let pruned = prune(&pool, &POLICY).await;

        assert_eq!(
            pruned,
            PrunedJobHistory {
                jobs: 1,
                log_lines: 2
            }
        );
        assert_eq!(list_job_logs(&pool, "new").await.unwrap().len(), 2);
        assert_eq!(count(&pool, "job_logs").await, 2);
        assert_eq!(count(&pool, "job_item_checkpoints").await, 1);
        assert_eq!(count(&pool, "job_token_usage_totals").await, 1);
        // Project usage is not job history: it stays, without its job.
        assert_eq!(count(&pool, "project_token_usage_events").await, 2);
    }

    #[tokio::test]
    async fn works_through_more_jobs_and_log_lines_than_one_step_holds() {
        let pool = setup().await;
        let jobs = JOBS_PER_PAGE * 2 + 10;
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
             INSERT INTO jobs (id, project_id, type, status, completed_at) \
             SELECT 'job-' || i, 'project-a', 'reindex_repo', 'completed', \
                    datetime('now', '-60 days', '+' || i || ' minutes') FROM n",
        )
        .bind(jobs)
        .execute(&pool)
        .await
        .unwrap();
        let lines = ROWS_PER_DELETE as i64 * 2;
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
             INSERT INTO job_logs (job_id, level, message) SELECT 'job-1', 'info', 'line' FROM n",
        )
        .bind(lines)
        .execute(&pool)
        .await
        .unwrap();

        let pruned = prune(&pool, &POLICY).await;

        assert_eq!(pruned.jobs as i64, jobs - 1);
        assert_eq!(pruned.log_lines as i64, lines);
        assert_eq!(remaining(&pool).await, [format!("job-{jobs}")]);
        assert_eq!(count(&pool, "job_logs").await, 0);
    }

    #[tokio::test]
    async fn an_age_that_is_off_or_beyond_any_date_deletes_nothing() {
        let pool = setup().await;
        for status in ["completed", "cancelled", "failed"] {
            for days_ago in [900, 901] {
                let id = format!("{status}-{days_ago}");
                finished(
                    &pool,
                    &id,
                    Some("project-a"),
                    "index_repo",
                    status,
                    days_ago,
                )
                .await;
            }
        }

        for days in [None, Some(1_000_000), Some(u32::MAX)] {
            let policy = JobHistoryConfig {
                retention_days: days,
                failed_retention_days: days,
            };
            assert_eq!(prune(&pool, &policy).await, PrunedJobHistory::default());
        }
        assert_eq!(count(&pool, "jobs").await, 6);

        // Each age is off on its own.
        let only_failed = JobHistoryConfig {
            retention_days: None,
            failed_retention_days: Some(30),
        };
        assert_eq!(prune(&pool, &only_failed).await.jobs, 1);
        assert!(!remaining(&pool).await.contains(&"failed-901".to_string()));
    }

    /// An analysis held back for weeks must still see that a newer one ran.
    #[tokio::test]
    async fn keeps_newer_pull_request_analyses_while_an_older_one_is_unfinished() {
        let pool = setup().await;
        let analysis = "analyze_pull_request";
        let a = Some("project-a");
        unfinished(&pool, "held", analysis, "paused", 50).await;
        finished(&pool, "newer", a, analysis, "completed", 40).await;
        finished(&pool, "newest", a, analysis, "completed", 35).await;
        sqlx::query("UPDATE jobs SET payload = json_object('pr_number', 7) WHERE id = 'newer'")
            .execute(&pool)
            .await
            .unwrap();

        prune(&pool, &POLICY).await;
        assert!(
            has_newer_full_pr_analysis_job(&pool, "project-a", 7, "held")
                .await
                .unwrap()
        );

        sqlx::query("UPDATE jobs SET status = 'cancelled' WHERE id = 'held'")
            .execute(&pool)
            .await
            .unwrap();
        prune(&pool, &POLICY).await;
        assert_eq!(remaining(&pool).await, ["held", "newest"]);
    }

    #[tokio::test]
    async fn finds_old_jobs_through_the_index() {
        let pool = setup().await;
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(&format!("EXPLAIN QUERY PLAN {FINISHED_JOBS_PAGE}"))
                .bind("completed")
                .bind("2026-01-01 00:00:00")
                .bind("")
                .bind("")
                .bind(0_i64)
                .bind(JOBS_PER_PAGE)
                .fetch_all(&pool)
                .await
                .unwrap();
        let steps: Vec<&str> = plan.iter().map(|row| row.3.as_str()).collect();
        assert!(
            steps
                .iter()
                .any(|step| step.contains("idx_jobs_status_completed_at")),
            "expected the finish-time index: {steps:?}"
        );
        assert!(
            !steps.iter().any(|step| step.starts_with("SCAN")),
            "no step may read the whole table: {steps:?}"
        );
    }
}
