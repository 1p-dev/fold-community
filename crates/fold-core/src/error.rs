//! Error types for Fold.
//!
//! Uses thiserror for ergonomic error definitions that integrate
//! with axum's response system.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    // Auth errors
    #[error("Not authenticated")]
    Unauthenticated,

    #[error("Insufficient permissions")]
    Forbidden,

    /// A refusal whose reason the caller needs, such as the setting an
    /// operator must change.
    #[error("Insufficient permissions: {0}")]
    PermissionDenied(String),

    #[error("Invalid token")]
    InvalidToken,

    /// An API or bootstrap token matching a publicly disclosed example key.
    #[error("{0}")]
    PublicTokenRefused(String),

    #[error("Token expired")]
    TokenExpired,

    #[error("Invalid credentials")]
    InvalidCredentials,

    // Resource errors
    #[error("Resource not found: {0}")]
    NotFound(String),

    #[error("Resource already exists: {0}")]
    AlreadyExists(String),

    #[error("Conflict: {0}")]
    Conflict(String),

    // Validation errors
    #[error("Validation error: {0}")]
    Validation(String),

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    // External service errors
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("Vector store error: {0}")]
    VectorStore(String),

    #[error("Embedding error: {0}")]
    Embedding(String),

    /// The embedding provider is temporarily unreachable (outage, quota,
    /// revoked credentials). Transient by contract: callers should pause and
    /// retry rather than treat affected work as permanently failed.
    #[error("Embedding provider unavailable: {0}")]
    EmbeddingUnavailable(String),

    /// No LLM provider is currently able to answer (no provider configured,
    /// auth/model unavailable such as 401/403, all providers deferred, 5xx or
    /// transport outage). Transient by contract: indexing jobs pause with
    /// `provider_unavailable` and auto-resume when a provider answers.
    #[error("LLM provider unavailable: {0}")]
    LlmUnavailable(String),

    #[error("LLM error: {0}")]
    Llm(String),

    #[error("GitHub API error: {0}")]
    GitHub(String),

    #[error("GitLab API error: {0}")]
    GitLab(String),

    #[error("Webhook error: {0}")]
    Webhook(String),

    /// A webhook delivery that failed authentication or targets a project
    /// with webhooks disabled (issue #55): the sender's problem, answered
    /// 401 and logged with its reason, never a server error.
    #[error("Webhook rejected: {0}")]
    WebhookRejected(String),

    // File errors
    #[error("File too large: max {max_size} bytes")]
    FileTooLarge { max_size: usize },

    #[error("Invalid file type: {0}")]
    InvalidFileType(String),

    #[error("File not found: {0}")]
    FileNotFound(String),

    // Rate limiting
    #[error("Rate limit exceeded")]
    RateLimitExceeded,

    // Generic errors
    #[error("Internal error: {0}")]
    Internal(String),

    #[error("Not implemented: {0}")]
    NotImplemented(String),

    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

impl Error {
    pub fn status_code(&self) -> StatusCode {
        match self {
            // 401
            Self::Unauthenticated
            | Self::InvalidToken
            | Self::PublicTokenRefused(_)
            | Self::TokenExpired
            | Self::WebhookRejected(_) => StatusCode::UNAUTHORIZED,

            // 403
            Self::Forbidden | Self::PermissionDenied(_) | Self::InvalidCredentials => {
                StatusCode::FORBIDDEN
            }

            // 404
            Self::NotFound(_) | Self::FileNotFound(_) => StatusCode::NOT_FOUND,

            // 409
            Self::AlreadyExists(_) | Self::Conflict(_) => StatusCode::CONFLICT,

            // 400
            Self::Validation(_) | Self::InvalidInput(_) | Self::InvalidFileType(_) => {
                StatusCode::BAD_REQUEST
            }

            // 413
            Self::FileTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,

            // 429
            Self::RateLimitExceeded => StatusCode::TOO_MANY_REQUESTS,

            // 501
            Self::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,

            // 503 — transient dependency outage; the caller can retry later
            Self::EmbeddingUnavailable(_) | Self::LlmUnavailable(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }

            // 502
            Self::GitHub(_) | Self::GitLab(_) | Self::Llm(_) => StatusCode::BAD_GATEWAY,

            // 500
            Self::Database(_)
            | Self::VectorStore(_)
            | Self::Embedding(_)
            | Self::Webhook(_)
            | Self::Internal(_)
            | Self::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Forbidden | Self::PermissionDenied(_) => "FORBIDDEN",
            Self::InvalidToken | Self::PublicTokenRefused(_) => "INVALID_TOKEN",
            Self::TokenExpired => "TOKEN_EXPIRED",
            Self::InvalidCredentials => "INVALID_CREDENTIALS",
            Self::NotFound(_) => "NOT_FOUND",
            Self::AlreadyExists(_) => "ALREADY_EXISTS",
            Self::Conflict(_) => "CONFLICT",
            Self::Validation(_) => "VALIDATION_ERROR",
            Self::InvalidInput(_) => "INVALID_INPUT",
            Self::Database(_) => "DATABASE_ERROR",
            Self::VectorStore(_) => "VECTOR_STORE_ERROR",
            Self::Embedding(_) => "EMBEDDING_ERROR",
            Self::EmbeddingUnavailable(_) => "EMBEDDING_UNAVAILABLE",
            Self::LlmUnavailable(_) => "LLM_UNAVAILABLE",
            Self::Llm(_) => "LLM_ERROR",
            Self::GitHub(_) => "GITHUB_ERROR",
            Self::GitLab(_) => "GITLAB_ERROR",
            Self::Webhook(_) => "WEBHOOK_ERROR",
            Self::WebhookRejected(_) => "WEBHOOK_REJECTED",
            Self::FileTooLarge { .. } => "FILE_TOO_LARGE",
            Self::InvalidFileType(_) => "INVALID_FILE_TYPE",
            Self::FileNotFound(_) => "FILE_NOT_FOUND",
            Self::RateLimitExceeded => "RATE_LIMIT_EXCEEDED",
            Self::Internal(_) => "INTERNAL_ERROR",
            Self::NotImplemented(_) => "NOT_IMPLEMENTED",
            Self::Other(_) => "UNKNOWN_ERROR",
        }
    }

    /// For LLM and embedding provider errors, return a member-safe message
    /// carrying only the HTTP status code (when present) and a general reason.
    /// Returns `None` for non-provider error variants.
    pub fn sanitised_provider_message(&self) -> Option<String> {
        match self {
            Self::Llm(msg) | Self::LlmUnavailable(msg) => {
                Some(crate::db::sanitise_llm_status_error(msg))
            }
            Self::Embedding(msg) | Self::EmbeddingUnavailable(msg) => {
                Some(crate::db::sanitise_embedding_status_error(msg))
            }
            _ => None,
        }
    }

    /// Format this error for an API caller: unrestricted global admins keep
    /// full provider error text; all other callers get only the status code
    /// and a general reason for provider errors.
    pub fn message_for_caller(&self, show_raw_provider: bool) -> String {
        if !show_raw_provider {
            if let Some(sanitised) = self.sanitised_provider_message() {
                return sanitised;
            }
        }
        self.to_string()
    }
}

/// Internal response extension carrying the original upstream provider error
/// text alongside a fail-closed sanitised HTTP response. Auth middlewares
/// remove this extension and restore the raw body exclusively for unrestricted
/// global administrators.
#[derive(Clone, Debug)]
pub(crate) struct RawProviderError {
    pub status: StatusCode,
    pub code: &'static str,
    pub raw_message: String,
}

/// Remove any [`RawProviderError`] extension from `response`, restoring the
/// full upstream error body only when `allow_raw` is true (unrestricted global
/// admin). All other callers keep the fail-closed sanitised response body.
pub(crate) fn maybe_restore_raw_provider_error(
    mut response: Response,
    allow_raw: bool,
) -> Response {
    let Some(raw) = response.extensions_mut().remove::<RawProviderError>() else {
        return response;
    };
    if !allow_raw {
        return response;
    }
    (
        raw.status,
        Json(json!({
            "error": {
                "code": raw.code,
                "message": raw.raw_message,
            }
        })),
    )
        .into_response()
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let code = self.error_code();
        let raw_message = self.to_string();

        let (message, raw_ext) = match self.sanitised_provider_message() {
            Some(sanitised) => {
                tracing::warn!(
                    error_code = code,
                    status = status.as_u16(),
                    error = %raw_message,
                    "Provider error returned from HTTP handler"
                );
                (
                    sanitised,
                    Some(RawProviderError {
                        status,
                        code,
                        raw_message,
                    }),
                )
            }
            None => (raw_message, None),
        };

        let mut response = (
            status,
            Json(json!({
                "error": {
                    "code": code,
                    "message": message,
                }
            })),
        )
            .into_response();

        if let Some(ext) = raw_ext {
            response.extensions_mut().insert(ext);
        }

        response
    }
}

// Convenience conversions
impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Self::Internal(format!("HTTP request failed: {}", err))
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Self::InvalidInput(format!("JSON parsing error: {}", err))
    }
}

impl From<fold_qdrant::Error> for Error {
    fn from(err: fold_qdrant::Error) -> Self {
        Self::VectorStore(err.to_string())
    }
}

impl From<fold_storage::Error> for Error {
    fn from(err: fold_storage::Error) -> Self {
        match err {
            fold_storage::Error::FileNotFound(msg) => Self::FileNotFound(msg),
            fold_storage::Error::InvalidInput(msg) => Self::InvalidInput(msg),
            fold_storage::Error::Internal(msg) => Self::Internal(msg),
            fold_storage::Error::Io(e) => Self::Internal(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn response_json(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn provider_errors_sanitise_by_default_and_restore_only_for_unrestricted_admin() {
        let raw_llm = "Provider team-billing returned 429 Too Many Requests: Gemini dunning decision is deny for billing account acme-org (key=abc-secret)";
        let raw_emb = "Provider error: Gemini error (403): API key abc-secret revoked for acme-org";

        for (err, expected_status, expected_code, expected_sanitised, expected_raw_sub) in [
            (
                Error::Llm(raw_llm.to_string()),
                StatusCode::BAD_GATEWAY,
                "LLM_ERROR",
                "LLM provider returned 429 (rate limited)",
                "team-billing",
            ),
            (
                Error::LlmUnavailable(raw_llm.to_string()),
                StatusCode::SERVICE_UNAVAILABLE,
                "LLM_UNAVAILABLE",
                "LLM provider returned 429 (rate limited)",
                "team-billing",
            ),
            (
                Error::Embedding(raw_emb.to_string()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "EMBEDDING_ERROR",
                "Embedding provider returned 403 (authentication failed)",
                "abc-secret",
            ),
            (
                Error::EmbeddingUnavailable(raw_emb.to_string()),
                StatusCode::SERVICE_UNAVAILABLE,
                "EMBEDDING_UNAVAILABLE",
                "Embedding provider returned 403 (authentication failed)",
                "abc-secret",
            ),
        ] {
            assert_eq!(err.message_for_caller(false), expected_sanitised);
            assert!(err.message_for_caller(true).contains(expected_raw_sub));

            // Fail closed by default (no middleware or allow_raw = false).
            let raw_resp = err.into_response();
            assert_eq!(raw_resp.status(), expected_status);
            assert!(raw_resp.extensions().get::<RawProviderError>().is_some());

            // Clone via building a fresh Error for the restore test.
            let denied = maybe_restore_raw_provider_error(raw_resp, false);
            assert!(denied.extensions().get::<RawProviderError>().is_none());
            assert_eq!(denied.status(), expected_status);
            let denied_body = response_json(denied).await;
            assert_eq!(denied_body["error"]["code"], expected_code);
            assert_eq!(denied_body["error"]["message"], expected_sanitised);
            let serialised = serde_json::to_string(&denied_body)
                .unwrap()
                .to_ascii_lowercase();
            for secret in ["gemini", "team-billing", "acme-org", "abc-secret", "dunning"] {
                assert!(!serialised.contains(secret), "leaked {secret}: {serialised}");
            }
        }

        // Unrestricted admin restores the full upstream error body and strips
        // the internal extension.
        let admin_resp =
            maybe_restore_raw_provider_error(Error::Llm(raw_llm.to_string()).into_response(), true);
        assert!(admin_resp.extensions().get::<RawProviderError>().is_none());
        assert_eq!(admin_resp.status(), StatusCode::BAD_GATEWAY);
        let admin_body = response_json(admin_resp).await;
        assert_eq!(admin_body["error"]["code"], "LLM_ERROR");
        assert!(admin_body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Gemini dunning decision is deny"));

        // Non-provider errors pass through unchanged with no extension.
        let validation = Error::Validation("Query cannot be empty".into()).into_response();
        assert!(validation.extensions().get::<RawProviderError>().is_none());
        let validation = maybe_restore_raw_provider_error(validation, false);
        assert_eq!(validation.status(), StatusCode::BAD_REQUEST);
        let val_body = response_json(validation).await;
        assert_eq!(
            val_body["error"]["message"],
            "Validation error: Query cannot be empty"
        );
    }
}
