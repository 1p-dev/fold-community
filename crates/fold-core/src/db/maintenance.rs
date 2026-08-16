//! Run-once maintenance flags.
//!
//! One-off healing or migration tasks (e.g. the issue #37 skip-marker
//! vector purge) record their completion here so they never re-run.

use crate::Result;

use super::DbPool;

/// True when the named one-time maintenance task has already completed.
pub async fn maintenance_flag_done(pool: &DbPool, name: &str) -> Result<bool> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT name FROM maintenance_flags WHERE name = ?")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(row.is_some())
}

/// Record a one-time maintenance task as completed so it never re-runs.
pub async fn set_maintenance_flag(pool: &DbPool, name: &str) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO maintenance_flags (name) VALUES (?)")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}
