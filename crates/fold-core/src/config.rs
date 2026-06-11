//! Configuration management for Fold.
//!
//! Loads configuration from environment variables with support for:
//! - Multiple OIDC auth providers via AUTH_PROVIDER_{NAME}_{FIELD} pattern
//! - Multiple LLM providers with fallback priority
//! - Database and vector store connections

use std::collections::HashMap;
use std::env;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json;

/// Global configuration instance
static CONFIG: OnceLock<Config> = OnceLock::new();

/// Get the global configuration
pub fn config() -> &'static Config {
    CONFIG.get_or_init(Config::from_env)
}

/// Initialize configuration (call once at startup)
pub fn init() -> &'static Config {
    config()
}

#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub qdrant: QdrantConfig,
    pub embedding: EmbeddingConfig,
    pub auth: AuthConfig,
    pub llm: LlmConfig,
    pub session: SessionConfig,
    pub storage: StorageConfig,
    pub indexing: IndexingConfig,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub public_url: String,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct QdrantConfig {
    pub url: String,
    pub collection_prefix: String,
}

#[derive(Debug, Clone)]
pub struct EmbeddingConfig {
    pub providers: Vec<EmbeddingProvider>,
    pub dimension: usize,
}

#[derive(Debug, Clone)]
pub struct EmbeddingProvider {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub priority: u8,
    pub search_priority: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub providers: HashMap<String, AuthProvider>,
    pub bootstrap_token: Option<String>,
    /// Pre-configured admin API key injected at boot. When set, the server
    /// ensures an admin user and matching token exist on startup.
    pub admin_api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthProvider {
    pub id: String,
    pub provider_type: AuthProviderType,
    pub display_name: String,
    pub issuer: Option<String>,
    pub client_id: String,
    pub client_secret: String,
    pub scopes: Vec<String>,
    pub icon: Option<String>,
    pub enabled: bool,
    /// GitHub App slug (e.g. "fold-g1") -- used to build install URLs.
    pub app_slug: Option<String>,
    /// GitHub App webhook secret for signature verification.
    pub webhook_secret: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthProviderType {
    Oidc,
    GitHub,
    GitLab,
}

impl std::str::FromStr for AuthProviderType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "oidc" => Ok(Self::Oidc),
            "github" => Ok(Self::GitHub),
            "gitlab" => Ok(Self::GitLab),
            _ => Err(format!("Unknown auth provider type: {}", s)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub providers: Vec<LlmProvider>,
}

#[derive(Debug, Clone)]
pub struct LlmProvider {
    /// Unique name/label for this provider instance
    pub name: String,
    /// Provider type for API format dispatch (e.g. "anthropic", "openai", "openai_compat").
    /// When None, falls back to `name`.
    pub provider_type: Option<String>,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub priority: u8,
    pub extra_headers: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub secret: String,
    pub max_age_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub attachments_path: String,
    pub summaries_path: String,
    pub max_attachment_size: usize,
    /// Base path for memory content storage (default: "fold")
    pub fold_path: String,
    /// Base path for cloned repositories (default: "/data/repos")
    pub repos_path: String,
}

#[derive(Debug, Clone)]
pub struct IndexingConfig {
    /// Maximum number of files to index in parallel (default: 4)
    pub concurrency_limit: usize,
    /// Maximum number of indexing jobs (IndexRepo, ReindexRepo) to run
    /// concurrently across all projects. Each project still runs at most
    /// one indexing job at a time, but this controls how many projects
    /// can index simultaneously. (default: 3)
    pub max_concurrent_indexing: usize,
    /// Whether to enable the OS-level file watcher for local projects.
    /// Disable this when running in Docker with network/shared filesystems
    /// (SMB, NFS, CIFS) where inotify events are not propagated.
    /// Use POST /projects/:id/notify-changes to push changes externally
    /// instead. (default: true, env: FILE_WATCHER_ENABLED)
    pub file_watcher_enabled: bool,
    /// Maximum chunk-summary LLM calls in flight at once per file.
    /// Multiplies with `concurrency_limit` (files in parallel) for total
    /// LLM pressure, so keep it modest. (default: 4, env: CHUNK_SUMMARY_CONCURRENCY)
    pub chunk_summary_concurrency: usize,
    /// Number of chunks summarised per LLM call (batched prompt with
    /// numbered sections). Cuts per-call overhead roughly by this factor.
    /// (default: 7, env: CHUNK_SUMMARY_BATCH)
    pub chunk_summary_batch: usize,
    /// Files with fewer trimmed characters than this are marked as done
    /// with a lightweight skip record instead of being summarised.
    /// (default: 20, env: INDEXING_MIN_FILE_CHARS)
    pub min_file_chars: usize,
}

impl Config {
    pub fn from_env() -> Self {
        match dotenvy::dotenv() {
            Ok(path) => {
                tracing::info!("Loaded .env from {}", path.display());
            }
            Err(dotenvy::Error::LineParse(line, col)) => {
                tracing::error!(
                    ".env parse error at column {} near: {:?} — values with spaces must be quoted (e.g. KEY=\"value with spaces\")",
                    col, line
                );
                tracing::warn!("Environment variables after the bad line were NOT loaded. Fix .env and restart.");
            }
            Err(dotenvy::Error::Io(_)) => {
                // No .env file found — that's fine, rely on actual env vars
            }
            Err(e) => {
                tracing::warn!(".env loading issue: {}", e);
            }
        }

        Self {
            server: ServerConfig {
                host: env_or("HOST", "0.0.0.0"),
                port: env_or("PORT", "8765").parse().expect("Invalid PORT"),
                public_url: env_or("PUBLIC_URL", "http://localhost:8765"),
                tls_cert_path: env::var("TLS_CERT_PATH").ok(),
                tls_key_path: env::var("TLS_KEY_PATH").ok(),
            },
            database: DatabaseConfig {
                path: env_or("DATABASE_PATH", "./data/fold.db"),
            },
            qdrant: QdrantConfig {
                url: env_or("QDRANT_URL", "http://localhost:6334"),
                collection_prefix: env_or("QDRANT_COLLECTION_PREFIX", "fold_"),
            },
            embedding: Self::parse_embedding_config(),
            auth: AuthConfig {
                providers: Self::parse_auth_providers(),
                bootstrap_token: env::var("ADMIN_BOOTSTRAP_TOKEN").ok(),
                admin_api_key: env::var("ADMIN_API_KEY").ok(),
            },
            llm: LlmConfig {
                providers: Self::parse_llm_providers(),
            },
            session: SessionConfig {
                secret: env::var("SESSION_SECRET").unwrap_or_else(|_| nanoid::nanoid!(32)),
                max_age_seconds: env_or("SESSION_MAX_AGE", "604800")
                    .parse()
                    .unwrap_or(604800), // 7 days
            },
            storage: StorageConfig {
                attachments_path: env_or("ATTACHMENTS_PATH", "./data/attachments"),
                summaries_path: env_or("SUMMARIES_PATH", "./data/summaries"),
                max_attachment_size: env_or("MAX_ATTACHMENT_SIZE", "10485760")
                    .parse()
                    .unwrap_or(10 * 1024 * 1024), // 10MB
                fold_path: env_or("FOLD_PATH", "fold"),
                repos_path: env_or("REPOS_PATH", "/data/repos"),
            },
            indexing: IndexingConfig {
                concurrency_limit: env_or("INDEXING_CONCURRENCY", "4").parse().unwrap_or(4),
                max_concurrent_indexing: env_or("JOB_MAX_CONCURRENT_INDEXING", "3")
                    .parse()
                    .unwrap_or(3),
                file_watcher_enabled: env_or("FILE_WATCHER_ENABLED", "true")
                    .parse()
                    .unwrap_or(true),
                chunk_summary_concurrency: env_or("CHUNK_SUMMARY_CONCURRENCY", "4")
                    .parse()
                    .unwrap_or(4),
                chunk_summary_batch: env_or("CHUNK_SUMMARY_BATCH", "7").parse().unwrap_or(7),
                min_file_chars: env_or("INDEXING_MIN_FILE_CHARS", "20").parse().unwrap_or(20),
            },
        }
    }

    /// Parse auth providers from environment variables.
    ///
    /// Pattern: AUTH_PROVIDER_{NAME}_{FIELD}
    /// Example:
    ///   AUTH_PROVIDER_GOOGLE_TYPE=oidc
    ///   AUTH_PROVIDER_GOOGLE_DISPLAY_NAME=Google
    ///   AUTH_PROVIDER_GOOGLE_ISSUER=https://accounts.google.com
    ///   AUTH_PROVIDER_GOOGLE_CLIENT_ID=xxx
    ///   AUTH_PROVIDER_GOOGLE_CLIENT_SECRET=xxx
    fn parse_auth_providers() -> HashMap<String, AuthProvider> {
        let mut providers = HashMap::new();
        let mut provider_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        // First pass: collect all provider names
        for (key, _) in env::vars() {
            if let Some(rest) = key.strip_prefix("AUTH_PROVIDER_") {
                if let Some(idx) = rest.find('_') {
                    let name = rest[..idx].to_lowercase();
                    provider_names.insert(name);
                }
            }
        }

        // Second pass: parse each provider
        for name in provider_names {
            let prefix = format!("AUTH_PROVIDER_{}_", name.to_uppercase());

            let provider_type = env::var(format!("{}TYPE", prefix))
                .ok()
                .and_then(|t| t.parse().ok());

            let Some(provider_type) = provider_type else {
                continue;
            };

            let client_id = match env::var(format!("{}CLIENT_ID", prefix)) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let client_secret = match env::var(format!("{}CLIENT_SECRET", prefix)) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let display_name =
                env::var(format!("{}DISPLAY_NAME", prefix)).unwrap_or_else(|_| name.clone());

            let issuer = env::var(format!("{}ISSUER", prefix)).ok();

            let scopes = env::var(format!("{}SCOPES", prefix))
                .unwrap_or_else(|_| "openid profile email".to_string())
                .split_whitespace()
                .map(String::from)
                .collect();

            let icon = env::var(format!("{}ICON", prefix)).ok();

            let enabled = env::var(format!("{}ENABLED", prefix))
                .map(|v| v.to_lowercase() != "false")
                .unwrap_or(true);

            let app_slug = env::var(format!("{}APP_SLUG", prefix)).ok();
            let webhook_secret = env::var(format!("{}WEBHOOK_SECRET", prefix)).ok();

            providers.insert(
                name.clone(),
                AuthProvider {
                    id: name,
                    provider_type,
                    display_name,
                    issuer,
                    client_id,
                    client_secret,
                    scopes,
                    icon,
                    enabled,
                    app_slug,
                    webhook_secret,
                },
            );
        }

        providers
    }

    /// Parse LLM providers from environment.
    ///
    /// Supports two patterns:
    /// 1. **Legacy shorthand**: `ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY`, `OPENAI_API_KEY`,
    ///    `OPENAI_COMPAT_BASE_URL` -- each creates one provider of the named type.
    /// 2. **Dynamic pattern**: `LLM_PROVIDER_{LABEL}_{FIELD}` -- allows multiple providers
    ///    of the same type with different models/endpoints. Fields:
    ///    - `TYPE` (required): anthropic, openai, openrouter, openai_compat, gemini
    ///    - `BASE_URL`: endpoint URL (defaults based on type)
    ///    - `MODEL`: model name (defaults based on type)
    ///    - `API_KEY`: authentication key (optional for openai_compat)
    ///    - `PRIORITY`: fallback order, lower = higher priority (default: 10)
    fn parse_llm_providers() -> Vec<LlmProvider> {
        let mut providers = Vec::new();

        // Anthropic/Claude (priority 1)
        if let Ok(api_key) = env::var("ANTHROPIC_API_KEY") {
            providers.push(LlmProvider {
                name: "anthropic".to_string(),
                provider_type: None,
                base_url: "https://api.anthropic.com/v1".to_string(),
                model: env_or("ANTHROPIC_MODEL", "claude-3-5-haiku-20241022"),
                api_key,
                priority: 1,
                extra_headers: None,
            });
        }

        // OpenRouter (priority 2) - disable with OPENROUTER_LLM_ENABLED=false
        if let Ok(api_key) = env::var("OPENROUTER_API_KEY") {
            let enabled = env::var("OPENROUTER_LLM_ENABLED")
                .map(|v| v.to_lowercase() != "false")
                .unwrap_or(true);
            if enabled {
                providers.push(LlmProvider {
                    name: "openrouter".to_string(),
                    provider_type: None,
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    model: env_or("OPENROUTER_MODEL", "meta-llama/llama-3-8b-instruct:free"),
                    api_key,
                    priority: 2,
                    extra_headers: None,
                });
            }
        }

        // OpenAI (priority 3)
        if let Ok(api_key) = env::var("OPENAI_API_KEY") {
            providers.push(LlmProvider {
                name: "openai".to_string(),
                provider_type: None,
                base_url: "https://api.openai.com/v1".to_string(),
                model: env_or("OPENAI_MODEL", "gpt-4o-mini"),
                api_key,
                priority: 3,
                extra_headers: None,
            });
        }

        // OpenAI-compatible / generic v1 endpoint (priority 4)
        // Works with CLI Proxy API, LiteLLM, LocalAI, vLLM, etc.
        if let Ok(base_url) = env::var("OPENAI_COMPAT_BASE_URL") {
            let api_key = env::var("OPENAI_COMPAT_API_KEY").unwrap_or_default();
            let priority = env_or("OPENAI_COMPAT_PRIORITY", "4").parse().unwrap_or(4);
            let extra_headers = env::var("OPENAI_COMPAT_EXTRA_HEADERS")
                .ok()
                .and_then(|v| serde_json::from_str(&v).ok());
            providers.push(LlmProvider {
                name: "openai_compat".to_string(),
                provider_type: Some("openai_compat".to_string()),
                base_url,
                model: env_or("OPENAI_COMPAT_MODEL", "default"),
                api_key,
                priority,
                extra_headers,
            });
        }

        // Dynamic providers: LLM_PROVIDER_{LABEL}_{FIELD}
        let mut label_names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

        for (key, _) in env::vars() {
            if let Some(rest) = key.strip_prefix("LLM_PROVIDER_") {
                if let Some(idx) = rest.find('_') {
                    let label = rest[..idx].to_lowercase();
                    label_names.insert(label);
                }
            }
        }

        for label in label_names {
            let prefix = format!("LLM_PROVIDER_{}_", label.to_uppercase());

            let provider_type = match env::var(format!("{}TYPE", prefix)) {
                Ok(t) => t.to_lowercase(),
                Err(_) => continue, // TYPE is required
            };

            let default_base_url = match provider_type.as_str() {
                "gemini" => "https://generativelanguage.googleapis.com/v1beta",
                "anthropic" => "https://api.anthropic.com/v1",
                "openrouter" => "https://openrouter.ai/api/v1",
                "openai" => "https://api.openai.com/v1",
                _ => "", // openai_compat and others: must provide BASE_URL
            };

            let base_url =
                env::var(format!("{}BASE_URL", prefix)).unwrap_or(default_base_url.to_string());

            if base_url.is_empty() {
                tracing::warn!(
                    label = %label,
                    provider_type = %provider_type,
                    "Skipping LLM provider: BASE_URL is required"
                );
                continue;
            }

            let default_model = match provider_type.as_str() {
                "gemini" => "gemini-1.5-flash",
                "anthropic" => "claude-3-5-haiku-20241022",
                "openrouter" => "meta-llama/llama-3-8b-instruct:free",
                "openai" => "gpt-4o-mini",
                _ => "default",
            };

            let model = env::var(format!("{}MODEL", prefix)).unwrap_or(default_model.to_string());

            let api_key = env::var(format!("{}API_KEY", prefix)).unwrap_or_default();

            let priority: u8 = env::var(format!("{}PRIORITY", prefix))
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10);

            let extra_headers = env::var(format!("{}EXTRA_HEADERS", prefix))
                .ok()
                .and_then(|v| serde_json::from_str(&v).ok());

            providers.push(LlmProvider {
                name: label,
                provider_type: Some(provider_type),
                base_url,
                model,
                api_key,
                priority,
                extra_headers,
            });
        }

        // Sort by priority
        providers.sort_by_key(|p| p.priority);
        providers
    }

    /// Parse embedding providers from environment.
    /// Supports Gemini, OpenAI, OpenRouter, and Ollama with automatic fallback ordering.
    fn parse_embedding_config() -> EmbeddingConfig {
        let mut providers = Vec::new();

        // Gemini embeddings (priority 1 - free tier, good quality)
        if let Ok(api_key) = env::var("GOOGLE_API_KEY") {
            providers.push(EmbeddingProvider {
                name: "gemini".to_string(),
                base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
                model: env_or("GEMINI_EMBEDDING_MODEL", "gemini-embedding-001"),
                api_key,
                priority: 1,
                search_priority: Some(5),
            });
        }

        // OpenAI embeddings (priority 2)
        if let Ok(api_key) = env::var("OPENAI_API_KEY") {
            providers.push(EmbeddingProvider {
                name: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                model: env_or("OPENAI_EMBEDDING_MODEL", "text-embedding-3-small"),
                api_key,
                priority: 2,
                search_priority: None,
            });
        }

        // OpenRouter embeddings (priority 3 - OpenAI-compatible)
        // Disable with OPENROUTER_EMBEDDING_ENABLED=false
        if let Ok(api_key) = env::var("OPENROUTER_API_KEY") {
            let enabled = env::var("OPENROUTER_EMBEDDING_ENABLED")
                .map(|v| v.to_lowercase() != "false")
                .unwrap_or(true);
            if enabled {
                providers.push(EmbeddingProvider {
                    name: "openrouter".to_string(),
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    model: env_or("OPENROUTER_EMBEDDING_MODEL", "openai/text-embedding-3-small"),
                    api_key,
                    priority: 3,
                    search_priority: None,
                });
            }
        }

        // Ollama embeddings - local/self-hosted (priority 10 for index, 1 for search)
        if let Ok(ollama_url) = env::var("OLLAMA_URL") {
            let priority = env_or("OLLAMA_PRIORITY", "10").parse().unwrap_or(10);
            let search_priority = env_or("OLLAMA_SEARCH_PRIORITY", "1").parse().unwrap_or(1);
            providers.push(EmbeddingProvider {
                name: "ollama".to_string(),
                base_url: ollama_url,
                model: env_or("OLLAMA_EMBEDDING_MODEL", "nomic-embed-text:latest"),
                api_key: String::new(), // No authentication needed
                priority,
                search_priority: Some(search_priority),
            });
        }

        // Sort by priority
        providers.sort_by_key(|p| p.priority);

        // Get dimension from env or use default based on first provider's model
        let default_dim = if providers.is_empty() {
            768 // Hash placeholder dimension - must match standard dimension
        } else {
            Self::embedding_dimension(&providers[0].model)
        };

        let dimension = env_or("EMBEDDING_DIMENSION", &default_dim.to_string())
            .parse()
            .unwrap_or(default_dim);

        EmbeddingConfig {
            providers,
            dimension,
        }
    }

    /// Get embedding dimension for known models
    /// All providers standardized on 768 dimensions for compatibility and flexibility.
    fn embedding_dimension(model: &str) -> usize {
        // Gemini models (native 768)
        if model.contains("gemini-embedding-001") {
            768
        }
        // OpenAI models (standardized to 768, uses dimensions parameter in API)
        else if model.contains("text-embedding-3-small") {
            768
        } else if model.contains("text-embedding-3-large") {
            768
        } else if model.contains("text-embedding-ada-002") {
            768
        }
        // Ollama models (various, but all standardized to 768)
        else if model.contains("nomic-embed-text") {
            768
        } else if model.contains("all-minilm") {
            768
        } else if model.contains("all-mpnet") {
            768
        } else if model.contains("bge-large") || model.contains("mxbai-embed-large") {
            768
        } else if model.contains("bge-base") || model.contains("bge-small") {
            768
        } else if model.contains("jina-embeddings-v2-base") {
            768
        } else if model.contains("jina-embeddings-v2-small") {
            768
        }
        // Sentence transformers (for reference, standardized)
        else if model.contains("MiniLM-L6") {
            768
        } else if model.contains("mpnet") {
            768
        } else {
            768 // Default - universal standard
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auth_provider_type_parsing() {
        assert_eq!(
            "oidc".parse::<AuthProviderType>().unwrap(),
            AuthProviderType::Oidc
        );
        assert_eq!(
            "github".parse::<AuthProviderType>().unwrap(),
            AuthProviderType::GitHub
        );
        assert_eq!(
            "GITLAB".parse::<AuthProviderType>().unwrap(),
            AuthProviderType::GitLab
        );
    }
}
