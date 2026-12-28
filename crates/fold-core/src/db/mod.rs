//! Database layer for Fold.
//!
//! Provides SQLite connection pooling and query modules
//! for all domain entities.

mod attachments;
mod connected_accounts;
mod git;
mod groups;
mod index_health;
mod job_history;
mod jobs;
mod links;
mod maintenance;
mod memories;
mod pool;
mod project_runtime;
mod projects;
mod providers;
mod sessions;
mod token_usage;
mod users;
mod write_gate;

// Re-export Qdrant client (actual implementation in services)
pub mod qdrant;

// Re-export all query modules
pub use attachments::*;
pub use connected_accounts::*;
pub use git::*;
pub use groups::*;
pub use index_health::*;
pub use job_history::*;
pub use jobs::*;
pub use links::*;
pub use maintenance::*;
pub use memories::*;
pub use project_runtime::*;
pub use projects::*;
pub use providers::*;
pub use sessions::*;
pub use token_usage::*;
pub use users::*;
pub use write_gate::*;

use crate::Result;
use tracing::info;

/// Type alias for the SQLite connection pool.
pub type DbPool = sqlx::SqlitePool;

/// Initialize the database connection pool.
///
/// Creates parent directories if needed and configures SQLite with
/// optimal settings for concurrent access.
pub async fn init_pool(path: &str) -> Result<DbPool> {
    let config = pool::PoolConfig::from_env();
    let max_connections = config.max_connections;
    let cache_size_kb = config.cache_size_kb;
    let mmap_size_bytes = config.mmap_size;
    let pool = pool::create_pool_with_config(path, config).await?;

    info!(
        path,
        max_connections, cache_size_kb, mmap_size_bytes, "Database pool initialized"
    );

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
        // Per-project override for the indexer's file size cap (#43)
        "ALTER TABLE projects ADD COLUMN max_file_bytes INTEGER",
        // Which LLM provider pays for a project's calls, and which providers
        // only serve the projects that name them
        "ALTER TABLE projects ADD COLUMN llm_provider_id TEXT REFERENCES llm_providers(id)",
        "ALTER TABLE llm_providers ADD COLUMN projects_only INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE project_token_usage_events ADD COLUMN llm_provider_id TEXT",
        // Distinguish user project pauses from provider-unavailable job pauses.
        "ALTER TABLE jobs ADD COLUMN blocked_reason TEXT",
        "CREATE INDEX IF NOT EXISTS idx_jobs_project_status ON jobs(project_id, status)",
        "CREATE INDEX IF NOT EXISTS idx_jobs_project_status_completed_at ON jobs(project_id, status, completed_at)",
        // Foreign-key indexes for ON DELETE SET NULL lookups when deleting memories
        "CREATE INDEX IF NOT EXISTS idx_git_commits_summary_memory ON git_commits(summary_memory_id)",
        "CREATE INDEX IF NOT EXISTS idx_git_pull_requests_memory ON git_pull_requests(memory_id)",
        // Expression index for cross-project file summary reuse by source content hash
        "CREATE INDEX IF NOT EXISTS idx_memories_meta_content_hash ON memories(json_extract(metadata, '$.content_hash'))",
        // Record which admin started a provider OAuth state
        "ALTER TABLE provider_oauth_states ADD COLUMN user_id TEXT",
        // Read-only API tokens. Existing tokens default to 0 and keep their access.
        "ALTER TABLE api_tokens ADD COLUMN read_only INTEGER NOT NULL DEFAULT 0",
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

    // Keep standalone migrations executable for existing installations even though
    // schema.sql is also applied idempotently at startup for fresh databases.
    let project_token_usage_migration =
        include_str!("../../../../migrations/004_project_token_usage.sql");
    for statement in project_token_usage_migration.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        if let Err(error) = sqlx::query(statement).execute(pool).await {
            tracing::debug!(sql = statement, %error, "Project token usage migration skipped");
        }
    }

    let project_pause_migration =
        include_str!("../../../../migrations/005_project_pause_runtime.sql");
    for statement in project_pause_migration.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        if let Err(error) = sqlx::query(statement).execute(pool).await {
            let message = error.to_string();
            if !message.contains("duplicate column") {
                tracing::debug!(sql = statement, %error, "Project pause migration skipped");
            }
        }
    }

    let index_job_token_usage_migration =
        include_str!("../../../../migrations/006_index_job_token_usage.sql");
    for statement in index_job_token_usage_migration.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        if let Err(error) = sqlx::query(statement).execute(pool).await {
            let message = error.to_string();
            if !message.contains("duplicate column") {
                tracing::debug!(
                    sql = statement,
                    %error,
                    "Index job token usage migration skipped"
                );
            }
        }
    }

    let reported_file_skips_migration =
        include_str!("../../../../migrations/007_reported_file_skips.sql");
    for statement in reported_file_skips_migration.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        if let Err(error) = sqlx::query(statement).execute(pool).await {
            tracing::debug!(sql = statement, %error, "Reported file skips migration skipped");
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
        assert!(
            table_names.contains(&"project_runtime_state"),
            "project_runtime_state table missing"
        );
        assert!(
            table_names.contains(&"job_item_checkpoints"),
            "job_item_checkpoints table missing"
        );
        assert!(
            table_names.contains(&"job_token_usage_totals"),
            "job_token_usage_totals table missing"
        );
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

        let job_columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(jobs)")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            job_columns
                .iter()
                .any(|column| column.1 == "blocked_reason"),
            "jobs.blocked_reason column missing"
        );

        let usage_columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(project_token_usage_events)")
                .fetch_all(&pool)
                .await
                .unwrap();
        for required in ["operation_kind", "job_id"] {
            assert!(
                usage_columns.iter().any(|column| column.1 == required),
                "project_token_usage_events.{required} column missing"
            );
        }
    }

    #[tokio::test]
    async fn existing_token_usage_table_receives_job_attribution_migration() {
        let pool = init_pool(":memory:").await.unwrap();
        for statement in [
            "CREATE TABLE projects (id TEXT PRIMARY KEY)",
            "CREATE TABLE jobs (
                id TEXT PRIMARY KEY,
                project_id TEXT,
                status TEXT,
                completed_at TEXT
            )",
            "CREATE TABLE project_token_usage_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                project_id TEXT NOT NULL,
                usage_kind TEXT NOT NULL,
                input_tokens INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL,
                total_tokens INTEGER NOT NULL,
                estimated INTEGER NOT NULL DEFAULT 0,
                recorded_at INTEGER NOT NULL
            )",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        run_migrations(&pool).await;

        let usage_columns: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as("PRAGMA table_info(project_token_usage_events)")
                .fetch_all(&pool)
                .await
                .unwrap();
        for required in ["operation_kind", "job_id", "llm_provider_id"] {
            assert!(
                usage_columns.iter().any(|column| column.1 == required),
                "legacy token usage table did not receive {required}"
            );
        }

        let aggregate_exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'job_token_usage_totals'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(aggregate_exists, 1);
    }

    /// `SELECT *` rows fail to decode when a column is missing, and a missing
    /// one is only logged at debug, so check the upgrade path by name.
    #[tokio::test]
    async fn existing_projects_and_providers_receive_the_provider_choice() {
        let pool = init_pool(":memory:").await.unwrap();
        for statement in [
            "CREATE TABLE projects (id TEXT PRIMARY KEY)",
            "CREATE TABLE llm_providers (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE)",
            "INSERT INTO projects (id) VALUES ('p')",
            "INSERT INTO llm_providers (id, name) VALUES ('l', 'house')",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        run_migrations(&pool).await;

        assert_eq!(
            get_project_llm_provider_id(&pool, "p").await.unwrap(),
            None,
            "existing projects stay on the server default"
        );
        let projects_only: i64 =
            sqlx::query_scalar("SELECT projects_only FROM llm_providers WHERE id = 'l'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(projects_only, 0, "existing providers stay in the default");
        assert!(
            sqlx::query("UPDATE projects SET llm_provider_id = 'missing' WHERE id = 'p'")
                .execute(&pool)
                .await
                .is_err(),
            "the added column enforces its foreign key"
        );
    }

    #[tokio::test]
    async fn existing_git_tables_receive_memory_fk_index_migrations() {
        let pool = init_pool(":memory:").await.unwrap();
        for statement in [
            "CREATE TABLE projects (id TEXT PRIMARY KEY)",
            "CREATE TABLE memories (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE)",
            "CREATE TABLE git_commits (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                sha TEXT NOT NULL,
                message TEXT NOT NULL,
                committed_at TEXT NOT NULL,
                summary_memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL
            )",
            "CREATE TABLE git_pull_requests (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                number INTEGER NOT NULL,
                title TEXT NOT NULL,
                state TEXT NOT NULL,
                created_at TEXT NOT NULL,
                memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL
            )",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        run_migrations(&pool).await;

        for index_name in [
            "idx_git_commits_summary_memory",
            "idx_git_pull_requests_memory",
        ] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
            )
            .bind(index_name)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(exists, 1, "expected migration to create {index_name}");
        }
    }
}
