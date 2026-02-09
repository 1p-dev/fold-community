//! Connected accounts database queries.
//!
//! Stores OAuth tokens for GitHub/GitLab accounts linked to Fold users.
//! A user may connect multiple accounts (e.g., personal and work GitHub).

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use super::DbPool;

// ============================================================================
// Types
// ============================================================================

/// Connected account record from the database.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct ConnectedAccount {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub provider_user_id: String,
    pub provider_username: String,
    pub access_token: String,
    pub scopes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Input for creating or updating a connected account.
#[derive(Debug, Clone)]
pub struct CreateConnectedAccount {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub provider_user_id: String,
    pub provider_username: String,
    pub access_token: String,
    pub scopes: Option<String>,
}

/// Connected account info safe to return to clients (no token).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectedAccountInfo {
    pub id: String,
    pub provider: String,
    pub provider_username: String,
    pub scopes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<ConnectedAccount> for ConnectedAccountInfo {
    fn from(a: ConnectedAccount) -> Self {
        Self {
            id: a.id,
            provider: a.provider,
            provider_username: a.provider_username,
            scopes: a.scopes,
            created_at: a.created_at,
            updated_at: a.updated_at,
        }
    }
}

// ============================================================================
// Queries
// ============================================================================

/// Create or update a connected account.
///
/// If the user already has an account for this provider + provider_user_id,
/// the token and username are updated instead of creating a duplicate.
pub async fn create_or_update_connected_account(
    pool: &DbPool,
    input: CreateConnectedAccount,
) -> Result<ConnectedAccount> {
    sqlx::query_as::<_, ConnectedAccount>(
        r#"
        INSERT INTO connected_accounts (id, user_id, provider, provider_user_id, provider_username, access_token, scopes)
        VALUES (?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT (user_id, provider, provider_user_id) DO UPDATE SET
            access_token = excluded.access_token,
            provider_username = excluded.provider_username,
            scopes = excluded.scopes,
            updated_at = datetime('now')
        RETURNING *
        "#,
    )
    .bind(&input.id)
    .bind(&input.user_id)
    .bind(&input.provider)
    .bind(&input.provider_user_id)
    .bind(&input.provider_username)
    .bind(&input.access_token)
    .bind(&input.scopes)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// List all connected accounts for a user.
///
/// Returns accounts ordered by most recently updated first.
pub async fn list_user_connected_accounts(
    pool: &DbPool,
    user_id: &str,
) -> Result<Vec<ConnectedAccount>> {
    sqlx::query_as::<_, ConnectedAccount>(
        r#"
        SELECT * FROM connected_accounts
        WHERE user_id = ?
        ORDER BY updated_at DESC
        "#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// List connected accounts for a user filtered by provider.
pub async fn list_user_connected_accounts_by_provider(
    pool: &DbPool,
    user_id: &str,
    provider: &str,
) -> Result<Vec<ConnectedAccount>> {
    sqlx::query_as::<_, ConnectedAccount>(
        r#"
        SELECT * FROM connected_accounts
        WHERE user_id = ? AND provider = ?
        ORDER BY updated_at DESC
        "#,
    )
    .bind(user_id)
    .bind(provider)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Get a connected account by ID.
pub async fn get_connected_account(
    pool: &DbPool,
    id: &str,
) -> Result<Option<ConnectedAccount>> {
    sqlx::query_as::<_, ConnectedAccount>("SELECT * FROM connected_accounts WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)
}

/// Get the access token from a connected account, verifying user ownership.
///
/// Returns None if the account doesn't exist or doesn't belong to the user.
pub async fn get_connected_account_token(
    pool: &DbPool,
    account_id: &str,
    user_id: &str,
) -> Result<Option<String>> {
    let result: Option<(String,)> = sqlx::query_as(
        r#"
        SELECT access_token FROM connected_accounts
        WHERE id = ? AND user_id = ?
        "#,
    )
    .bind(account_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    Ok(result.map(|(token,)| token))
}

/// Delete a connected account.
///
/// Only deletes if it belongs to the specified user.
pub async fn delete_connected_account(
    pool: &DbPool,
    id: &str,
    user_id: &str,
) -> Result<bool> {
    let result = sqlx::query(
        "DELETE FROM connected_accounts WHERE id = ? AND user_id = ?",
    )
    .bind(id)
    .bind(user_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() > 0)
}

/// Count connected accounts for a user.
pub async fn count_user_connected_accounts(pool: &DbPool, user_id: &str) -> Result<i64> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM connected_accounts WHERE user_id = ?")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    Ok(count)
}
