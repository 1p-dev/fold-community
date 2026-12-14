//! Configuration management for Fold.
//!
//! Loads configuration from environment variables with support for:
//! - Multiple OIDC auth providers via AUTH_PROVIDER_{NAME}_{FIELD} pattern
//! - Multiple LLM providers with fallback priority
//! - Database and vector store connections

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json;

/// Global configuration instance
static CONFIG: OnceLock<Config> = OnceLock::new();

const LOW_MEMORY_LIMIT_BYTES: u64 = 512 * 1024 * 1024;

/// Return the effective cgroup memory limit when running inside a container.
pub(crate) fn cgroup_memory_limit_bytes() -> Option<u64> {
    cgroup_memory_limit_candidates()
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|value| parse_cgroup_memory_limit(&value))
        .min()
}

/// Whether Fold should use defaults intended for memory-constrained containers.
pub(crate) fn use_low_memory_profile() -> bool {
    cgroup_memory_limit_bytes().is_some_and(|limit| limit <= LOW_MEMORY_LIMIT_BYTES)
}

fn parse_cgroup_memory_limit(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("max") {
        return None;
    }
    value.parse().ok()
}

fn cgroup_memory_limit_candidates() -> Vec<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("/sys/fs/cgroup/memory.max"),
        PathBuf::from("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
    ];

    if let Ok(cgroups) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in cgroups.lines() {
            let mut fields = line.splitn(3, ':');
            let _hierarchy = fields.next();
            let controllers = fields.next().unwrap_or_default();
            let relative_path = fields.next().unwrap_or_default().trim_start_matches('/');

            if controllers.is_empty() {
                candidates.push(
                    PathBuf::from("/sys/fs/cgroup")
                        .join(relative_path)
                        .join("memory.max"),
                );
            } else if controllers
                .split(',')
                .any(|controller| controller == "memory")
            {
                candidates.push(
                    PathBuf::from("/sys/fs/cgroup/memory")
                        .join(relative_path)
                        .join("memory.limit_in_bytes"),
                );
            }
        }
    }

    candidates
}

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
    /// Whether an OAuth sign-in that matches no existing user or connected
    /// account may create a new member account.
    ///
    /// Configured via `AUTH_PROVIDER_{NAME}_ALLOW_NEW_USERS`. Defaults to
    /// `false` for all provider types (GitHub, GitLab, and OIDC) so unknown
    /// users cannot self-register unless an operator opts in explicitly.
    pub allow_new_users: bool,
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
    /// Maximum number of files to index in parallel across all project jobs.
    /// A single job may use every available slot. (default: 4)
    pub concurrency_limit: usize,
    /// Maximum number of indexing jobs (IndexRepo, ReindexRepo) to run
    /// concurrently across all projects. Each project still runs at most
    /// one indexing job at a time, but this controls how many projects
    /// can index simultaneously. (default: 2)
    ///
    /// Environment: `JOB_MAX_CONCURRENT_INDEXING`. The compatibility alias
    /// `FOLD_MAX_CONCURRENT_INDEX_JOBS` is also accepted.
    pub max_concurrent_indexing: usize,
    /// Whether to enable the OS-level file watcher for local projects.
    /// Disable this when running in Docker with network/shared filesystems
    /// (SMB, NFS, CIFS) where inotify events are not propagated.
    /// Use POST /projects/:id/notify-changes to push changes externally
    /// instead. (default: true, env: FILE_WATCHER_ENABLED)
    ///
    /// `FOLD_FILE_WATCHER_ENABLED` is accepted as a compatibility alias.
    pub file_watcher_enabled: bool,
    /// Maximum summary LLM calls in flight across all files and project jobs.
    /// A single file or job may use every available slot.
    /// (default: 6, env: CHUNK_SUMMARY_CONCURRENCY)
    pub chunk_summary_concurrency: usize,
    /// Number of chunks summarised per LLM call (batched prompt with
    /// numbered sections). Cuts per-call overhead roughly by this factor.
    /// (default: 7, env: CHUNK_SUMMARY_BATCH)
    pub chunk_summary_batch: usize,
    /// Files with fewer trimmed characters than this are marked as done
    /// with a lightweight skip record instead of being summarised.
    /// (default: 20, env: INDEXING_MIN_FILE_CHARS)
    pub min_file_chars: usize,
    /// Files larger than this are recorded as skipped with reason
    /// `file_too_large` instead of being indexed. A project may raise or
    /// lower it for itself; this is the fallback when it does not.
    ///
    /// Large files are worth indexing, but they are not free: a 25 MB
    /// export is thousands of chunks and thousands of summariser calls.
    /// (default: 25 MiB, env: INDEXING_MAX_FILE_BYTES)
    pub max_file_bytes: usize,
    /// Hard byte ceiling on one chunk. Matches the per-section window the
    /// chunk summariser prompts with, so no chunk is silently truncated
    /// out of its own summary or shipped whole to the embedder.
    /// (default: 16000, env: INDEXING_MAX_CHUNK_BYTES)
    pub max_chunk_bytes: usize,
}

/// Fallback ceiling on the size of a file the indexer will read.
pub const DEFAULT_MAX_FILE_BYTES: usize = 25 * 1024 * 1024;

/// Fallback ceiling on the size of a single chunk.
pub const DEFAULT_MAX_CHUNK_BYTES: usize = 16_000;

/// Resolve a project's index size cap from its stored override.
///
/// One home for the rule so the indexer, the stats endpoint and the file
/// endpoints cannot disagree about what a project's limit is. A
/// non-positive stored value is treated as unset — a project row that
/// somehow holds 0 should fall back to the default, not index nothing.
pub fn effective_max_file_bytes(override_bytes: Option<i64>) -> u64 {
    override_bytes
        .filter(|bytes| *bytes > 0)
        .map(|bytes| bytes as u64)
        .unwrap_or_else(|| config().indexing.max_file_bytes as u64)
}

impl IndexingConfig {
    fn from_env() -> Self {
        Self::from_lookup_with_profile(|key| env::var(key).ok(), use_low_memory_profile())
    }

    fn from_lookup<F>(lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self::from_lookup_with_profile(lookup, false)
    }

    fn from_lookup_with_profile<F>(mut lookup: F, _low_memory: bool) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        // The low-memory profile previously used 2 files per project and 1
        // summary call per file. Process-wide gates retain the four-file
        // ceiling while allowing a modest increase to six total summary calls.
        let (default_file_concurrency, default_project_concurrency, default_summary_concurrency) =
            (4, 2, 6);

        let concurrency_limit = parse_positive_usize(
            lookup_config_value(&mut lookup, "INDEXING_CONCURRENCY", None),
            default_file_concurrency,
        );
        let max_concurrent_indexing = parse_positive_usize(
            lookup_config_value(
                &mut lookup,
                "JOB_MAX_CONCURRENT_INDEXING",
                Some("FOLD_MAX_CONCURRENT_INDEX_JOBS"),
            ),
            default_project_concurrency,
        );
        let file_watcher_enabled = parse_bool(
            lookup_config_value(
                &mut lookup,
                "FILE_WATCHER_ENABLED",
                Some("FOLD_FILE_WATCHER_ENABLED"),
            ),
            true,
        );
        let chunk_summary_concurrency = parse_positive_usize(
            lookup_config_value(&mut lookup, "CHUNK_SUMMARY_CONCURRENCY", None),
            default_summary_concurrency,
        );
        let chunk_summary_batch = parse_positive_usize(
            lookup_config_value(&mut lookup, "CHUNK_SUMMARY_BATCH", None),
            7,
        );
        let min_file_chars = lookup_config_value(&mut lookup, "INDEXING_MIN_FILE_CHARS", None)
            .and_then(|value| value.parse().ok())
            .unwrap_or(20);
        let max_file_bytes = parse_positive_usize(
            lookup_config_value(&mut lookup, "INDEXING_MAX_FILE_BYTES", None),
            DEFAULT_MAX_FILE_BYTES,
        );
        let max_chunk_bytes = parse_positive_usize(
            lookup_config_value(&mut lookup, "INDEXING_MAX_CHUNK_BYTES", None),
            DEFAULT_MAX_CHUNK_BYTES,
        );

        Self {
            concurrency_limit,
            max_concurrent_indexing,
            file_watcher_enabled,
            chunk_summary_concurrency,
            chunk_summary_batch,
            min_file_chars,
            max_file_bytes,
            max_chunk_bytes,
        }
    }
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
            indexing: IndexingConfig::from_env(),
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
        Self::parse_auth_providers_from_iter(env::vars())
    }

    /// Parse auth providers from an arbitrary key-value iterator (for testing).
    pub fn parse_auth_providers_from_iter<I>(vars: I) -> HashMap<String, AuthProvider>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let env_map: HashMap<String, String> = vars.into_iter().collect();
        let mut providers = HashMap::new();
        let mut provider_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        // First pass: collect all provider names
        for key in env_map.keys() {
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

            let provider_type = env_map
                .get(&format!("{}TYPE", prefix))
                .and_then(|t| t.parse().ok());

            let Some(provider_type) = provider_type else {
                continue;
            };

            let Some(client_id) = env_map.get(&format!("{}CLIENT_ID", prefix)).cloned() else {
                continue;
            };

            let Some(client_secret) = env_map.get(&format!("{}CLIENT_SECRET", prefix)).cloned()
            else {
                continue;
            };

            let display_name = env_map
                .get(&format!("{}DISPLAY_NAME", prefix))
                .cloned()
                .unwrap_or_else(|| name.clone());

            let issuer = env_map.get(&format!("{}ISSUER", prefix)).cloned();

            let scopes = env_map
                .get(&format!("{}SCOPES", prefix))
                .cloned()
                .unwrap_or_else(|| "openid profile email".to_string())
                .split_whitespace()
                .map(String::from)
                .collect();

            let icon = env_map.get(&format!("{}ICON", prefix)).cloned();

            let enabled = parse_bool(env_map.get(&format!("{}ENABLED", prefix)).cloned(), true);

            // OAuth/OIDC sign-in refuses unknown users by default across all
            // provider types; operators who want open sign-up must opt in.
            let allow_new_users_default = false;
            let allow_new_users = parse_bool(
                env_map.get(&format!("{}ALLOW_NEW_USERS", prefix)).cloned(),
                allow_new_users_default,
            );

            let app_slug = env_map.get(&format!("{}APP_SLUG", prefix)).cloned();
            let webhook_secret = env_map.get(&format!("{}WEBHOOK_SECRET", prefix)).cloned();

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
                    allow_new_users,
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
        Self::parse_embedding_config_from_lookup(|key| env::var(key).ok())
    }

    /// Parse embedding providers from an arbitrary key lookup (for testing).
    pub fn parse_embedding_config_from_lookup<F>(lookup: F) -> EmbeddingConfig
    where
        F: Fn(&str) -> Option<String>,
    {
        let lookup_or =
            |key: &str, default: &str| lookup(key).unwrap_or_else(|| default.to_string());
        let mut providers = Vec::new();

        // Gemini embeddings (priority 1 - free tier, good quality)
        if let Some(api_key) = lookup("GOOGLE_API_KEY") {
            match parse_gemini_embedding_base_url(lookup("GEMINI_EMBEDDING_BASE_URL")) {
                Ok(base_url) => {
                    providers.push(EmbeddingProvider {
                        name: "gemini".to_string(),
                        base_url,
                        model: lookup_or("GEMINI_EMBEDDING_MODEL", "gemini-embedding-001"),
                        api_key,
                        priority: 1,
                        search_priority: Some(5),
                    });
                }
                Err(reason) => {
                    tracing::error!(
                        reason,
                        "Invalid GEMINI_EMBEDDING_BASE_URL; skipping environment Gemini embedding provider (any existing stored gemini row remains unchanged and in use)"
                    );
                }
            }
        }

        // OpenAI embeddings (priority 2)
        if let Some(api_key) = lookup("OPENAI_API_KEY") {
            providers.push(EmbeddingProvider {
                name: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                model: lookup_or("OPENAI_EMBEDDING_MODEL", "text-embedding-3-small"),
                api_key,
                priority: 2,
                search_priority: None,
            });
        }

        // OpenRouter embeddings (priority 3 - OpenAI-compatible)
        // Disable with OPENROUTER_EMBEDDING_ENABLED=false
        if let Some(api_key) = lookup("OPENROUTER_API_KEY") {
            let enabled = lookup("OPENROUTER_EMBEDDING_ENABLED")
                .map(|v| v.to_lowercase() != "false")
                .unwrap_or(true);
            if enabled {
                providers.push(EmbeddingProvider {
                    name: "openrouter".to_string(),
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    model: lookup_or(
                        "OPENROUTER_EMBEDDING_MODEL",
                        "openai/text-embedding-3-small",
                    ),
                    api_key,
                    priority: 3,
                    search_priority: None,
                });
            }
        }

        // Ollama embeddings - local/self-hosted (priority 10 for index, 1 for search)
        if let Some(ollama_url) = lookup("OLLAMA_URL") {
            let priority = lookup_or("OLLAMA_PRIORITY", "10").parse().unwrap_or(10);
            let search_priority = lookup_or("OLLAMA_SEARCH_PRIORITY", "1")
                .parse()
                .unwrap_or(1);
            providers.push(EmbeddingProvider {
                name: "ollama".to_string(),
                base_url: ollama_url,
                model: lookup_or("OLLAMA_EMBEDDING_MODEL", "nomic-embed-text:latest"),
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

        let dimension = lookup_or("EMBEDDING_DIMENSION", &default_dim.to_string())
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

pub const DEFAULT_GEMINI_EMBEDDING_BASE_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta";

/// Parse and validate `GEMINI_EMBEDDING_BASE_URL`.
///
/// Unset or empty/whitespace falls back to [`DEFAULT_GEMINI_EMBEDDING_BASE_URL`].
/// Any non-empty value must be an `https` URL (or `http` strictly for loopback
/// hosts: `localhost`, `127.0.0.0/8`, `::1`) with a host and without userinfo,
/// query parameters, or fragments; trailing slashes are stripped.
fn parse_gemini_embedding_base_url(
    raw: Option<String>,
) -> std::result::Result<String, &'static str> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_GEMINI_EMBEDDING_BASE_URL.to_string());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_GEMINI_EMBEDDING_BASE_URL.to_string());
    }

    let parsed = url::Url::parse(trimmed).map_err(|_| "malformed URL")?;
    let loopback = matches!(parsed.host(), Some(url::Host::Ipv4(a)) if a.is_loopback())
        || matches!(parsed.host(), Some(url::Host::Ipv6(a)) if a.is_loopback())
        || parsed.host_str().is_some_and(|h| h.eq_ignore_ascii_case("localhost"));
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback) {
        return Err("scheme must be https (http only for loopback)");
    }
    if parsed.host_str().is_none() {
        return Err("missing host");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("userinfo is not allowed");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("query string and fragment are not allowed");
    }

    Ok(trimmed.trim_end_matches('/').to_string())
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

fn lookup_config_value<F>(lookup: &mut F, key: &str, alias: Option<&str>) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    if let Some(value) = lookup(key) {
        return Some(value);
    }

    alias.and_then(lookup)
}

fn parse_positive_usize(value: Option<String>, default: usize) -> usize {
    value
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
        .max(1)
}

fn parse_bool(value: Option<String>, default: bool) -> bool {
    let Some(value) = value else {
        return default;
    };

    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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

    #[test]
    fn indexing_config_uses_memory_safe_defaults() {
        let config = IndexingConfig::from_lookup(|_| None);

        assert_eq!(config.concurrency_limit, 4);
        assert_eq!(config.max_concurrent_indexing, 2);
        assert!(config.file_watcher_enabled);
        assert_eq!(config.chunk_summary_concurrency, 6);
        assert_eq!(config.chunk_summary_batch, 7);
        assert_eq!(config.min_file_chars, 20);
    }

    #[test]
    fn indexing_config_accepts_fold_compatibility_aliases() {
        let values = HashMap::from([
            ("FOLD_FILE_WATCHER_ENABLED", "false"),
            ("FOLD_MAX_CONCURRENT_INDEX_JOBS", "2"),
        ]);

        let config = IndexingConfig::from_lookup(|key| values.get(key).map(ToString::to_string));

        assert!(!config.file_watcher_enabled);
        assert_eq!(config.max_concurrent_indexing, 2);
    }

    #[test]
    fn canonical_indexing_variables_take_precedence_and_zero_is_clamped() {
        let values = HashMap::from([
            ("FILE_WATCHER_ENABLED", "ON"),
            ("FOLD_FILE_WATCHER_ENABLED", "false"),
            ("JOB_MAX_CONCURRENT_INDEXING", "0"),
            ("FOLD_MAX_CONCURRENT_INDEX_JOBS", "5"),
            ("INDEXING_CONCURRENCY", "0"),
        ]);

        let config = IndexingConfig::from_lookup(|key| values.get(key).map(ToString::to_string));

        assert!(config.file_watcher_enabled);
        assert_eq!(config.max_concurrent_indexing, 1);
        assert_eq!(config.concurrency_limit, 1);
    }

    #[test]
    fn indexing_concurrency_can_be_overridden_above_the_default() {
        let values = HashMap::from([("JOB_MAX_CONCURRENT_INDEXING", "8")]);

        let config = IndexingConfig::from_lookup(|key| values.get(key).map(ToString::to_string));

        assert_eq!(config.max_concurrent_indexing, 8);
    }

    #[test]
    fn low_memory_indexing_profile_uses_global_parallelism_limits() {
        let config = IndexingConfig::from_lookup_with_profile(|_| None, true);

        assert_eq!(config.max_concurrent_indexing, 2);
        assert_eq!(config.concurrency_limit, 4);
        assert_eq!(config.chunk_summary_concurrency, 6);
    }

    #[test]
    fn cgroup_memory_limit_parser_handles_v1_and_v2_values() {
        assert_eq!(parse_cgroup_memory_limit("268435456\n"), Some(268_435_456));
        assert_eq!(parse_cgroup_memory_limit("max\n"), None);
        assert_eq!(parse_cgroup_memory_limit("not-a-number"), None);
    }

    #[test]
    fn github_provider_disallows_new_users_by_default() {
        let vars = vec![
            ("AUTH_PROVIDER_GITHUB_TYPE".into(), "github".into()),
            ("AUTH_PROVIDER_GITHUB_CLIENT_ID".into(), "cid".into()),
            ("AUTH_PROVIDER_GITHUB_CLIENT_SECRET".into(), "csec".into()),
        ];

        let providers = Config::parse_auth_providers_from_iter(vars);
        let github = providers.get("github").expect("github provider parsed");

        assert!(github.enabled);
        assert!(!github.allow_new_users);
    }

    #[test]
    fn github_provider_allows_new_users_when_explicitly_enabled() {
        let vars = vec![
            ("AUTH_PROVIDER_GITHUB_TYPE".into(), "github".into()),
            ("AUTH_PROVIDER_GITHUB_CLIENT_ID".into(), "cid".into()),
            ("AUTH_PROVIDER_GITHUB_CLIENT_SECRET".into(), "csec".into()),
            (
                "AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS".into(),
                "true".into(),
            ),
        ];

        let providers = Config::parse_auth_providers_from_iter(vars);
        let github = providers.get("github").expect("github provider parsed");

        assert!(github.allow_new_users);
    }

    #[test]
    fn github_provider_allow_new_users_fails_closed_on_invalid_values() {
        for bad in ["", "maybe", "ture", "false", "0", "no"] {
            let vars = vec![
                ("AUTH_PROVIDER_GITHUB_TYPE".into(), "github".into()),
                ("AUTH_PROVIDER_GITHUB_CLIENT_ID".into(), "cid".into()),
                ("AUTH_PROVIDER_GITHUB_CLIENT_SECRET".into(), "csec".into()),
                ("AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS".into(), bad.into()),
            ];
            let providers = Config::parse_auth_providers_from_iter(vars);
            let github = providers.get("github").expect("github provider parsed");
            assert!(
                !github.allow_new_users,
                "expected allow_new_users=false for value {bad:?}"
            );
        }
    }

    #[test]
    fn non_github_providers_disallow_new_users_by_default_and_honour_opt_in() {
        let vars = vec![
            ("AUTH_PROVIDER_CORP_TYPE".into(), "oidc".into()),
            ("AUTH_PROVIDER_CORP_CLIENT_ID".into(), "cid".into()),
            ("AUTH_PROVIDER_CORP_CLIENT_SECRET".into(), "csec".into()),
            ("AUTH_PROVIDER_GITLAB_TYPE".into(), "gitlab".into()),
            ("AUTH_PROVIDER_GITLAB_CLIENT_ID".into(), "gid".into()),
            ("AUTH_PROVIDER_GITLAB_CLIENT_SECRET".into(), "gsec".into()),
            (
                "AUTH_PROVIDER_GITLAB_ALLOW_NEW_USERS".into(),
                "true".into(),
            ),
            ("AUTH_PROVIDER_GITLAB_ENABLED".into(), "0".into()),
        ];

        let providers = Config::parse_auth_providers_from_iter(vars);
        assert!(!providers["corp"].allow_new_users);
        assert!(providers["corp"].enabled);
        assert!(providers["gitlab"].allow_new_users);
        assert!(!providers["gitlab"].enabled);
    }

    #[test]
    fn gemini_embedding_base_url_defaults_when_unset_or_blank() {
        for raw in [None, Some(""), Some("   ")] {
            let mut values = HashMap::from([("GOOGLE_API_KEY", "test-key")]);
            if let Some(v) = raw {
                values.insert("GEMINI_EMBEDDING_BASE_URL", v);
            }
            let cfg = Config::parse_embedding_config_from_lookup(|k| {
                values.get(k).map(ToString::to_string)
            });
            assert_eq!(cfg.providers.len(), 1);
            assert_eq!(cfg.providers[0].name, "gemini");
            assert_eq!(cfg.providers[0].base_url, DEFAULT_GEMINI_EMBEDDING_BASE_URL);
        }
    }

    #[test]
    fn gemini_embedding_base_url_accepts_proxy_and_trims_slashes() {
        for (raw, expected) in [
            (
                "https://proxy.example.com/gemini/v1beta",
                "https://proxy.example.com/gemini/v1beta",
            ),
            (
                "  https://proxy.example.com/gemini/v1beta///  ",
                "https://proxy.example.com/gemini/v1beta",
            ),
            (
                "http://127.0.0.1:8080/gemini/v1beta/",
                "http://127.0.0.1:8080/gemini/v1beta",
            ),
            (
                "http://localhost:8080/gemini/v1beta/",
                "http://localhost:8080/gemini/v1beta",
            ),
            (
                "http://[::1]:8080/gemini/v1beta",
                "http://[::1]:8080/gemini/v1beta",
            ),
        ] {
            let values = HashMap::from([
                ("GOOGLE_API_KEY", "p1m_test"),
                ("GEMINI_EMBEDDING_BASE_URL", raw),
            ]);
            let cfg = Config::parse_embedding_config_from_lookup(|k| {
                values.get(k).map(ToString::to_string)
            });
            assert_eq!(cfg.providers.len(), 1, "raw={raw:?}");
            assert_eq!(cfg.providers[0].base_url, expected, "raw={raw:?}");
        }
    }

    #[test]
    fn gemini_embedding_base_url_rejects_invalid_values_without_falling_back_to_google() {
        for bad in [
            "proxy.example.com/gemini/v1beta",
            "http://proxy.example.com/gemini/v1beta",
            "http://10.0.0.5:8080/gemini/v1beta",
            "ftp://proxy.example.com/gemini/v1beta",
            "https://proxy.example.com/gemini/v1beta?extra=1",
            "https://proxy.example.com/gemini/v1beta#frag",
            "https://user:pass@proxy.example.com/gemini/v1beta",
            "///",
        ] {
            let values = HashMap::from([
                ("GOOGLE_API_KEY", "p1m_test"),
                ("GEMINI_EMBEDDING_BASE_URL", bad),
            ]);
            let cfg = Config::parse_embedding_config_from_lookup(|k| {
                values.get(k).map(ToString::to_string)
            });
            assert!(
                cfg.providers.is_empty(),
                "expected invalid GEMINI_EMBEDDING_BASE_URL {bad:?} to fail closed"
            );
        }
    }
}
