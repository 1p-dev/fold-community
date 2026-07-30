//! Per-project provider token accounting.
//!
//! Usage rows intentionally contain no provider identity. Callers must pass a canonical
//! project ID, never a project slug, and only successful provider calls are recorded.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use super::DbPool;
use crate::{Error, Result};

pub const TOKEN_USAGE_RETENTION_DAYS: i64 = 7;
const TOKEN_USAGE_RETENTION_MILLISECONDS: i64 = TOKEN_USAGE_RETENTION_DAYS * 24 * 60 * 60 * 1000;
const RETENTION_CLEANUP_INTERVAL_MILLISECONDS: i64 = 60 * 60 * 1000;

static LAST_RETENTION_CLEANUP: AtomicI64 = AtomicI64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectTokenUsageKind {
    Llm,
    Semantic,
}

impl ProjectTokenUsageKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Semantic => "semantic",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewProjectTokenUsage<'a> {
    /// Canonical `projects.id`; callers must resolve slugs before recording.
    pub project_id: &'a str,
    pub kind: ProjectTokenUsageKind,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    /// True when any count was deterministically estimated rather than provider-reported.
    pub estimated: bool,
    pub recorded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTokenUsageTotals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub llm_tokens: i64,
    pub semantic_tokens: i64,
    pub requests: i64,
    pub estimated_requests: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTokenUsageDay {
    pub date: NaiveDate,
    #[serde(flatten)]
    pub totals: ProjectTokenUsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTokenUsageRange {
    pub from: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub totals: ProjectTokenUsageTotals,
    pub daily: Vec<ProjectTokenUsageDay>,
}

#[derive(Debug, FromRow)]
struct ProjectTokenUsageDayRow {
    usage_date: String,
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: i64,
    llm_tokens: i64,
    semantic_tokens: i64,
    requests: i64,
    estimated_requests: i64,
}

/// Persist one successful provider call against one canonical project ID.
pub async fn record_project_token_usage(
    pool: &DbPool,
    usage: NewProjectTokenUsage<'_>,
) -> Result<()> {
    if usage.project_id.trim().is_empty() {
        return Err(Error::InvalidInput(
            "A canonical project ID is required for token accounting".to_string(),
        ));
    }
    if usage.input_tokens < 0 || usage.output_tokens < 0 || usage.total_tokens < 0 {
        return Err(Error::InvalidInput(
            "Token counts cannot be negative".to_string(),
        ));
    }
    if usage.total_tokens != usage.input_tokens.saturating_add(usage.output_tokens) {
        return Err(Error::InvalidInput(
            "Total tokens must equal input tokens plus output tokens".to_string(),
        ));
    }

    sqlx::query(
        r#"
        INSERT INTO project_token_usage_events (
            project_id, usage_kind, input_tokens, output_tokens,
            total_tokens, estimated, recorded_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(usage.project_id)
    .bind(usage.kind.as_str())
    .bind(usage.input_tokens)
    .bind(usage.output_tokens)
    .bind(usage.total_tokens)
    .bind(usage.estimated)
    .bind(usage.recorded_at.timestamp_millis())
    .execute(pool)
    .await?;

    maybe_purge_expired_project_token_usage(pool, Utc::now()).await;
    Ok(())
}

/// Return an exact half-open UTC range grouped into UTC calendar days.
pub async fn get_project_token_usage_daily(
    pool: &DbPool,
    project_id: &str,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<ProjectTokenUsageRange> {
    if project_id.trim().is_empty() {
        return Err(Error::InvalidInput(
            "A canonical project ID is required for token accounting".to_string(),
        ));
    }
    if from >= until {
        return Err(Error::Validation(
            "Token usage range must have from before until".to_string(),
        ));
    }
    if until.signed_duration_since(from) > Duration::days(TOKEN_USAGE_RETENTION_DAYS) {
        return Err(Error::Validation(format!(
            "Token usage range cannot exceed {TOKEN_USAGE_RETENTION_DAYS} days"
        )));
    }

    let rows = sqlx::query_as::<_, ProjectTokenUsageDayRow>(
        r#"
        SELECT
            date(recorded_at / 1000, 'unixepoch') AS usage_date,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(total_tokens), 0) AS total_tokens,
            COALESCE(SUM(CASE WHEN usage_kind = 'llm' THEN total_tokens ELSE 0 END), 0)
                AS llm_tokens,
            COALESCE(SUM(CASE WHEN usage_kind = 'semantic' THEN total_tokens ELSE 0 END), 0)
                AS semantic_tokens,
            COUNT(*) AS requests,
            COALESCE(SUM(estimated), 0) AS estimated_requests
        FROM project_token_usage_events
        WHERE project_id = ?
          AND recorded_at >= ?
          AND recorded_at < ?
        GROUP BY usage_date
        ORDER BY usage_date ASC
        "#,
    )
    .bind(project_id)
    .bind(from.timestamp_millis())
    .bind(until.timestamp_millis())
    .fetch_all(pool)
    .await?;

    let mut totals = ProjectTokenUsageTotals::default();
    let mut daily = Vec::with_capacity(rows.len());
    for row in rows {
        let date = NaiveDate::parse_from_str(&row.usage_date, "%Y-%m-%d").map_err(|error| {
            Error::Internal(format!("Invalid token usage date in database: {error}"))
        })?;
        let day_totals = ProjectTokenUsageTotals {
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            total_tokens: row.total_tokens,
            llm_tokens: row.llm_tokens,
            semantic_tokens: row.semantic_tokens,
            requests: row.requests,
            estimated_requests: row.estimated_requests,
        };
        add_usage_totals(&mut totals, &day_totals);
        daily.push(ProjectTokenUsageDay {
            date,
            totals: day_totals,
        });
    }

    Ok(ProjectTokenUsageRange {
        from,
        until,
        totals,
        daily,
    })
}

/// Delete rows older than the seven-day rolling retention window.
pub async fn purge_expired_project_token_usage(pool: &DbPool, now: DateTime<Utc>) -> Result<u64> {
    let cutoff = now
        .timestamp_millis()
        .saturating_sub(TOKEN_USAGE_RETENTION_MILLISECONDS);
    let result = sqlx::query("DELETE FROM project_token_usage_events WHERE recorded_at < ?")
        .bind(cutoff)
        .execute(pool)
        .await?;
    LAST_RETENTION_CLEANUP.store(now.timestamp_millis(), Ordering::Release);
    Ok(result.rows_affected())
}

/// Start an hourly retention sweep that also runs when there is no provider traffic.
///
/// The returned sender owns the task lifetime. Dropping it closes the shutdown channel,
/// allowing the task and its database handle to finish cleanly.
pub fn start_project_token_usage_retention_task(pool: DbPool) -> watch::Sender<()> {
    start_project_token_usage_retention_task_with_interval(
        pool,
        StdDuration::from_millis(RETENTION_CLEANUP_INTERVAL_MILLISECONDS as u64),
    )
}

fn start_project_token_usage_retention_task_with_interval(
    pool: DbPool,
    cleanup_interval: StdDuration,
) -> watch::Sender<()> {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(());
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(cleanup_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Startup performs an immediate purge. Consume the interval's immediate tick so
        // this task begins with the first scheduled maintenance window.
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(error) = purge_expired_project_token_usage(&pool, Utc::now()).await {
                        tracing::warn!(%error, "Failed to purge expired project token usage");
                    }
                }
                result = shutdown_rx.changed() => {
                    if result.is_err() {
                        break;
                    }
                }
            }
        }
    });
    shutdown_tx
}

async fn maybe_purge_expired_project_token_usage(pool: &DbPool, now: DateTime<Utc>) {
    let now_epoch = now.timestamp_millis();
    let last_cleanup = LAST_RETENTION_CLEANUP.load(Ordering::Relaxed);
    if now_epoch >= last_cleanup
        && now_epoch.saturating_sub(last_cleanup) < RETENTION_CLEANUP_INTERVAL_MILLISECONDS
    {
        return;
    }
    if LAST_RETENTION_CLEANUP
        .compare_exchange(last_cleanup, now_epoch, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    if let Err(error) = purge_expired_project_token_usage(pool, now).await {
        tracing::warn!(%error, "Failed to purge expired project token usage");
    }
}

fn add_usage_totals(target: &mut ProjectTokenUsageTotals, value: &ProjectTokenUsageTotals) {
    target.input_tokens = target.input_tokens.saturating_add(value.input_tokens);
    target.output_tokens = target.output_tokens.saturating_add(value.output_tokens);
    target.total_tokens = target.total_tokens.saturating_add(value.total_tokens);
    target.llm_tokens = target.llm_tokens.saturating_add(value.llm_tokens);
    target.semantic_tokens = target.semantic_tokens.saturating_add(value.semantic_tokens);
    target.requests = target.requests.saturating_add(value.requests);
    target.estimated_requests = target
        .estimated_requests
        .saturating_add(value.estimated_requests);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    async fn setup() -> DbPool {
        let pool = db::init_pool(":memory:").await.unwrap();
        db::migrate(&pool).await.unwrap();
        for project_id in ["project-a", "project-b"] {
            sqlx::query(
                "INSERT INTO projects (id, slug, name, provider, root_path) VALUES (?, ?, ?, 'local', ?)",
            )
            .bind(project_id)
            .bind(project_id)
            .bind(project_id)
            .bind(format!("/tmp/{project_id}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    fn utc_midnight() -> DateTime<Utc> {
        Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
    }

    async fn record(
        pool: &DbPool,
        project_id: &str,
        kind: ProjectTokenUsageKind,
        input: i64,
        output: i64,
        estimated: bool,
        recorded_at: DateTime<Utc>,
    ) {
        record_project_token_usage(
            pool,
            NewProjectTokenUsage {
                project_id,
                kind,
                input_tokens: input,
                output_tokens: output,
                total_tokens: input + output,
                estimated,
                recorded_at,
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn daily_query_is_project_scoped_and_uses_half_open_range() {
        let pool = setup().await;
        let today = utc_midnight();
        let until = today + Duration::days(1);
        record(
            &pool,
            "project-a",
            ProjectTokenUsageKind::Llm,
            100,
            20,
            false,
            today - Duration::hours(1),
        )
        .await;
        record(
            &pool,
            "project-a",
            ProjectTokenUsageKind::Semantic,
            40,
            0,
            true,
            today + Duration::hours(1),
        )
        .await;
        record(
            &pool,
            "project-b",
            ProjectTokenUsageKind::Llm,
            9_000,
            1_000,
            false,
            today + Duration::hours(1),
        )
        .await;
        record(
            &pool,
            "project-a",
            ProjectTokenUsageKind::Llm,
            1,
            0,
            false,
            until - Duration::milliseconds(1),
        )
        .await;
        record(
            &pool,
            "project-a",
            ProjectTokenUsageKind::Llm,
            999,
            1,
            false,
            until,
        )
        .await;

        let usage =
            get_project_token_usage_daily(&pool, "project-a", today - Duration::hours(12), until)
                .await
                .unwrap();

        assert_eq!(usage.daily.len(), 2);
        assert_eq!(usage.totals.input_tokens, 141);
        assert_eq!(usage.totals.output_tokens, 20);
        assert_eq!(usage.totals.total_tokens, 161);
        assert_eq!(usage.totals.llm_tokens, 121);
        assert_eq!(usage.totals.semantic_tokens, 40);
        assert_eq!(usage.totals.requests, 3);
        assert_eq!(usage.totals.estimated_requests, 1);
    }

    #[tokio::test]
    async fn retention_cleanup_removes_only_rows_older_than_seven_days() {
        let pool = setup().await;
        let now = Utc::now();
        let cutoff = now - Duration::days(TOKEN_USAGE_RETENTION_DAYS);
        for recorded_at in [cutoff - Duration::milliseconds(1), cutoff] {
            sqlx::query(
                r#"
                INSERT INTO project_token_usage_events (
                    project_id, usage_kind, input_tokens, output_tokens,
                    total_tokens, estimated, recorded_at
                ) VALUES ('project-a', 'llm', 1, 1, 2, 0, ?)
                "#,
            )
            .bind(recorded_at.timestamp_millis())
            .execute(&pool)
            .await
            .unwrap();
        }

        let removed = purge_expired_project_token_usage(&pool, now).await.unwrap();
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_token_usage_events")
            .fetch_one(&pool)
            .await
            .unwrap();

        assert_eq!(removed, 1);
        assert_eq!(remaining, 1);
    }

    #[tokio::test]
    async fn periodic_retention_cleanup_runs_without_usage_writes() {
        let pool = setup().await;
        sqlx::query(
            r#"
            INSERT INTO project_token_usage_events (
                project_id, usage_kind, input_tokens, output_tokens,
                total_tokens, estimated, recorded_at
            ) VALUES ('project-a', 'llm', 1, 1, 2, 0, ?)
            "#,
        )
        .bind(
            (Utc::now() - Duration::days(TOKEN_USAGE_RETENTION_DAYS) - Duration::seconds(1))
                .timestamp_millis(),
        )
        .execute(&pool)
        .await
        .unwrap();

        let shutdown = start_project_token_usage_retention_task_with_interval(
            pool.clone(),
            StdDuration::from_millis(10),
        );
        tokio::time::timeout(StdDuration::from_secs(1), async {
            loop {
                let remaining: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM project_token_usage_events")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                if remaining == 0 {
                    break;
                }
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await
        .expect("periodic retention sweep did not run");

        drop(shutdown);
    }

    #[tokio::test]
    async fn query_rejects_ranges_longer_than_retention() {
        let pool = setup().await;
        let until = Utc::now();
        let error = get_project_token_usage_daily(
            &pool,
            "project-a",
            until - Duration::days(TOKEN_USAGE_RETENTION_DAYS + 1),
            until,
        )
        .await
        .unwrap_err();

        assert!(matches!(error, Error::Validation(_)));
    }
}
