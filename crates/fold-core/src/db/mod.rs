//! Database layer for Fold.
//!
//! Provides SQLite connection pooling and query modules
//! for all domain entities.

mod attachments;
mod connected_accounts;
mod git;
mod groups;
mod jobs;
mod links;
mod memories;
mod pool;
mod projects;
mod providers;
mod sessions;
mod users;

// Re-export Qdrant client (actual implementation in services)
pub mod qdrant;

// Re-export all query modules
pub use attachments::*;
pub use connected_accounts::*;
pub use git::*;
pub use groups::*;
pub use jobs::*;
pub use links::*;
pub use memories::*;
pub use projects::*;
pub use providers::*;
pub use sessions::*;
pub use users::*;

use crate::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::path::Path;
use std::str::FromStr;
use tracing::info;

/// Type alias for the SQLite connection pool.
pub type DbPool = sqlx::SqlitePool;

/// Initialize the database connection pool.
///
/// Creates parent directories if needed and configures SQLite with
/// optimal settings for concurrent access.
pub async fn init_pool(path: &str) -> Result<DbPool> {
    // Create parent directories if they don't exist
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }

    // Configure connection options with pragmas for performance
    let options = SqliteConnectOptions::from_str(path)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(std::time::Duration::from_secs(30))
        // Enable foreign keys
        .foreign_keys(true)
        // Increase cache size (negative = KB)
        .pragma("cache_size", "-64000")
        // Memory-mapped I/O (256MB)
        .pragma("mmap_size", "268435456")
        // Temp store in memory
        .pragma("temp_store", "memory");

    let pool = SqlitePoolOptions::new()
        .max_connections(10)
        .min_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(30))
        .connect_with(options)
        .await?;

    info!("Database pool initialized: {}", path);

    Ok(pool)
}

/// Initialize the database schema.
///
/// Applies the complete schema from schema.sql. Uses IF NOT EXISTS
/// clauses so it's safe to run multiple times.
pub async fn initialize_schema(pool: &DbPool) -> Result<()> {
    let schema = include_str!("../../schema.sql");

    info!("Initializing database schema");

    // Execute schema SQL (contains multiple statements)
    // Split by semicolons and execute each statement
    let mut deferred_indexes: Vec<String> = Vec::new();
    for statement in schema.split(';') {
        // Strip comment lines, keeping only actual SQL
        let clean_stmt: String = statement
            .lines()
            .filter(|line| !line.trim().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let clean_stmt = clean_stmt.trim();
        if clean_stmt.is_empty() {
            continue;
        }
        if let Err(e) = sqlx::query(clean_stmt).execute(pool).await {
            // On existing databases, CREATE INDEX may fail if the column
            // hasn't been added by migrations yet. We run migrations below
            // and re-try failed indexes.
            if clean_stmt.to_uppercase().contains("CREATE INDEX") {
                tracing::debug!(error = %e, "Index creation deferred (will retry after migrations)");
                deferred_indexes.push(clean_stmt.to_string());
            } else {
                return Err(e.into());
            }
        }
    }

    // Run additive migrations for existing databases.
    // These are safe to run multiple times (ignore "duplicate column" errors).
    run_migrations(pool).await;

    // Retry any deferred index creation now that migrations have run
    for sql in &deferred_indexes {
        if let Err(e) = sqlx::query(sql).execute(pool).await {
            tracing::warn!(error = %e, sql, "Index creation failed even after migrations");
        }
    }

    info!("Database schema initialized successfully");

    Ok(())
}

/// Run additive schema migrations for existing databases.
///
/// Each migration is an ALTER TABLE or similar statement that may fail
/// if the column/table already exists. Errors are silently ignored.
async fn run_migrations(pool: &DbPool) {
    let migrations = [
        // Add connect_user_id to oauth_states for "connect account" flow
        "ALTER TABLE oauth_states ADD COLUMN connect_user_id TEXT",
        // GitHub App: add refresh token and expiry to connected accounts
        "ALTER TABLE connected_accounts ADD COLUMN refresh_token TEXT",
        "ALTER TABLE connected_accounts ADD COLUMN token_expires_at TEXT",
        "ALTER TABLE connected_accounts ADD COLUMN refresh_token_expires_at TEXT",
        "ALTER TABLE connected_accounts ADD COLUMN installation_id INTEGER",
        // Store connected_account_id on projects for token refresh
        "ALTER TABLE projects ADD COLUMN connected_account_id TEXT",
        // Drop chunks table -- chunks are now stored as memories
        "DROP TABLE IF EXISTS chunks",
        // Add project_group column for grouping projects
        "ALTER TABLE projects ADD COLUMN project_group TEXT",
        "CREATE INDEX IF NOT EXISTS idx_projects_group ON projects(project_group)",
        // Index on name for search/sort
        "CREATE INDEX IF NOT EXISTS idx_projects_name ON projects(name)",
        // Per-project recency decay floor (bounded-curve plateau)
        "ALTER TABLE projects ADD COLUMN decay_strength_floor REAL",
    ];

    for sql in &migrations {
        if let Err(e) = sqlx::query(sql).execute(pool).await {
            // "duplicate column name" is expected on repeat runs -- ignore it
            let msg = e.to_string();
            if !msg.contains("duplicate column") {
                tracing::debug!(sql, error = %e, "Migration skipped");
            }
        }
    }
}

/// Alias for initialize_schema for backward compatibility.
/// Deprecated: Use initialize_schema instead.
pub async fn migrate(pool: &DbPool) -> Result<()> {
    initialize_schema(pool).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_init_pool_in_memory() {
        let pool = init_pool(":memory:").await.unwrap();
        assert!(pool.size() > 0);
    }

    #[tokio::test]
    async fn test_schema_initialization() {
        let pool = init_pool(":memory:").await.unwrap();
        initialize_schema(&pool).await.unwrap();

        // Verify core tables exist
        let tables: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        )
        .fetch_all(&pool)
        .await
        .unwrap();

        let table_names: Vec<&str> = tables.iter().map(|(n,)| n.as_str()).collect();

        // Check core required tables
        assert!(table_names.contains(&"projects"), "projects table missing");
        assert!(table_names.contains(&"memories"), "memories table missing");
        assert!(
            table_names.contains(&"memory_links"),
            "memory_links table missing"
        );
        assert!(table_names.contains(&"jobs"), "jobs table missing");
        assert!(table_names.contains(&"users"), "users table missing");
        assert!(table_names.contains(&"sessions"), "sessions table missing");
        assert!(
            table_names.contains(&"api_tokens"),
            "api_tokens table missing"
        );

        // Verify we have at least the core tables (minus repositories)
        assert!(
            table_names.len() >= 8,
            "Expected at least 8 tables, got {}: {:?}",
            table_names.len(),
            table_names
        );
    }
}
