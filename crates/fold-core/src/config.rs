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
    /// Default HTTP request timeout for every LLM call, in seconds.
    /// Configured via `LLM_REQUEST_TIMEOUT_SECS` (default: 120).
    /// Can be overridden per provider via `timeout_secs` on the LLM provider row.
    pub llm_request_timeout_secs: u64,
    pub session: SessionConfig,
    pub storage: StorageConfig,
    pub indexing: IndexingConfig,
    pub job_history: JobHistoryConfig,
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
    /// (default: 6, or 1 when every enabled LLM provider is local and unset;
    /// env: CHUNK_SUMMARY_CONCURRENCY)
    pub chunk_summary_concurrency: usize,
    /// True when `CHUNK_SUMMARY_CONCURRENCY` was explicitly set in env.
    /// An explicit value always wins over the local-provider default of 1.
    pub chunk_summary_concurrency_explicit: bool,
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
    /// Hard byte ceiling on one chunk. Sections have lower limits of their
    /// own, so this only makes them smaller; files indexed in the older
    /// format are cut with it when their vectors are rebuilt.
    /// (default: 16000, env: INDEXING_MAX_CHUNK_BYTES)
    pub max_chunk_bytes: usize,
}

/// How long finished jobs and their logs are kept. `None` keeps them for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobHistoryConfig {
    /// Days a completed or cancelled job is kept. (default: 14, 0 = for good,
    /// env: JOB_HISTORY_RETENTION_DAYS)
    pub retention_days: Option<u32>,
    /// Days a failed job is kept. When unset it is 30, or `retention_days`
    /// where that is longer or off, so that asking for more history never
    /// leaves failures with less. (0 = for good,
    /// env: JOB_HISTORY_FAILED_RETENTION_DAYS)
    pub failed_retention_days: Option<u32>,
}

/// Default age at which completed and cancelled jobs are deleted.
pub const DEFAULT_JOB_HISTORY_RETENTION_DAYS: u32 = 14;

/// Default age at which failed jobs are deleted.
pub const DEFAULT_JOB_HISTORY_FAILED_RETENTION_DAYS: u32 = 30;

/// Default HTTP request timeout for LLM calls (seconds).
pub const DEFAULT_LLM_REQUEST_TIMEOUT_SECS: u64 = 120;

/// Default summary LLM concurrency when at least one non-local provider is enabled
/// (or no LLM provider is configured yet).
pub const DEFAULT_CHUNK_SUMMARY_CONCURRENCY: usize = 6;

/// Fallback ceiling on the size of a file the indexer will read.
pub const DEFAULT_MAX_FILE_BYTES: usize = 25 * 1024 * 1024;

/// Fallback ceiling on the size of a single chunk.
pub const DEFAULT_MAX_CHUNK_BYTES: usize = 16_000;

/// Literal check (with no DNS lookup) for whether an LLM provider is local.
///
/// A provider counts as local iff:
/// - its `provider_type` is `"ollama"` (case-insensitive), or
/// - its `base_url` parses with a host that is literally `localhost`
///   (case-insensitive) or a loopback IP literal (`127.0.0.0/8`, `::1`).
///
/// Container hostnames (e.g. `http://gateway:18789/v1`) and private IP
/// literals (`10.x`, `172.16-31.x`, `192.168.x`) are NOT local.
pub fn is_local_llm_provider(provider_type: &str, base_url: &str) -> bool {
    if provider_type.eq_ignore_ascii_case("ollama") {
        return true;
    }
    let Ok(parsed) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    match parsed.host() {
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// True when at least one LLM provider is present and every provider is local.
pub fn all_llm_providers_local(providers: &[LlmProvider]) -> bool {
    !providers.is_empty()
        && providers.iter().all(|p| {
            let pt = p.provider_type.as_deref().unwrap_or(&p.name);
            is_local_llm_provider(pt, &p.base_url)
        })
}

/// Parse `LLM_REQUEST_TIMEOUT_SECS` from an arbitrary lookup (for testing).
/// Unset, empty, zero, or non-numeric values fall back to
/// [`DEFAULT_LLM_REQUEST_TIMEOUT_SECS`] (120).
pub fn parse_llm_request_timeout_secs_from_lookup<F>(lookup: F) -> u64
where
    F: Fn(&str) -> Option<String>,
{
    lookup("LLM_REQUEST_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .unwrap_or(DEFAULT_LLM_REQUEST_TIMEOUT_SECS)
}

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
    fn from_env_with_local_llm(all_llm_local: bool) -> Self {
        Self::from_lookup_with_options(
            |key| env::var(key).ok(),
            use_low_memory_profile(),
            all_llm_local,
        )
    }

    /// Resolve effective summary concurrency given whether every currently
    /// enabled LLM provider is local. An explicit `CHUNK_SUMMARY_CONCURRENCY`
    /// always wins; otherwise all-local defaults to 1 and non-local/empty
    /// defaults to [`DEFAULT_CHUNK_SUMMARY_CONCURRENCY`] (6).
    pub fn effective_chunk_summary_concurrency(&self, all_llm_local: bool) -> usize {
        if self.chunk_summary_concurrency_explicit {
            self.chunk_summary_concurrency.max(1)
        } else if all_llm_local {
            1
        } else {
            DEFAULT_CHUNK_SUMMARY_CONCURRENCY
        }
    }

    #[cfg(test)]
    fn from_lookup<F>(lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self::from_lookup_with_options(lookup, false, false)
    }

    #[cfg(test)]
    fn from_lookup_with_profile<F>(lookup: F, low_memory: bool) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        Self::from_lookup_with_options(lookup, low_memory, false)
    }

    fn from_lookup_with_options<F>(mut lookup: F, _low_memory: bool, all_llm_local: bool) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        // The low-memory profile previously used 2 files per project and 1
        // summary call per file. Process-wide gates retain the four-file
        // ceiling while allowing a modest increase to six total summary calls.
        let (default_file_concurrency, default_project_concurrency) = (4, 2);
        let default_summary_concurrency = if all_llm_local {
            1
        } else {
            DEFAULT_CHUNK_SUMMARY_CONCURRENCY
        };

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
        let raw_chunk_summary = lookup_config_value(&mut lookup, "CHUNK_SUMMARY_CONCURRENCY", None);
        let parsed_chunk_summary = raw_chunk_summary
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .and_then(|v| v.parse::<usize>().ok());
        let chunk_summary_concurrency_explicit = parsed_chunk_summary.is_some();
        let chunk_summary_concurrency = parsed_chunk_summary
            .unwrap_or(default_summary_concurrency)
            .max(1);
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
            chunk_summary_concurrency_explicit,
            chunk_summary_batch,
            min_file_chars,
            max_file_bytes,
            max_chunk_bytes,
        }
    }
}

impl JobHistoryConfig {
    fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let retention_days = parse_retention_days(
            &mut lookup,
            "JOB_HISTORY_RETENTION_DAYS",
            Some(DEFAULT_JOB_HISTORY_RETENTION_DAYS),
        );
        let failed_retention_days = parse_retention_days(
            &mut lookup,
            "JOB_HISTORY_FAILED_RETENTION_DAYS",
            retention_days.map(|days| days.max(DEFAULT_JOB_HISTORY_FAILED_RETENTION_DAYS)),
        );
        Self {
            retention_days,
            failed_retention_days,
        }
    }

    /// True when nothing is ever deleted.
    pub fn is_off(&self) -> bool {
        self.retention_days.is_none() && self.failed_retention_days.is_none()
    }
}

/// Read a retention age in whole days. Blank counts as unset and 0 as off.
///
/// Deleting cannot be undone, so a value that is not a number of days (`14d`,
/// `-1`, `never`) keeps the history rather than falling back to the default.
fn parse_retention_days<F>(lookup: &mut F, key: &str, default: Option<u32>) -> Option<u32>
where
    F: FnMut(&str) -> Option<String>,
{
    let Some(value) = non_blank_value(lookup(key)) else {
        return default;
    };
    match trim_setting_wrappers(&value).parse::<u32>() {
        Ok(0) => None,
        Ok(days) => Some(days),
        Err(_) => {
            tracing::warn!(
                "{key} is not a whole number of days; keeping this job history. Set 0 to keep it on purpose"
            );
            None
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

        let llm_providers = Self::parse_llm_providers();
        let all_llm_local = all_llm_providers_local(&llm_providers);
        let llm_request_timeout_secs =
            parse_llm_request_timeout_secs_from_lookup(|key| env::var(key).ok());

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
                bootstrap_token: env_non_blank("ADMIN_BOOTSTRAP_TOKEN"),
                admin_api_key: env_non_blank("ADMIN_API_KEY"),
            },
            llm: LlmConfig {
                providers: llm_providers,
            },
            llm_request_timeout_secs,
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
            indexing: IndexingConfig::from_env_with_local_llm(all_llm_local),
            job_history: JobHistoryConfig::from_lookup(|key| env::var(key).ok()),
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
    ///    of the same type with different models/endpoints. Labels may contain underscores
    ///    because fields are matched by known suffixes:
    ///    - `TYPE` (required): anthropic, openai, openrouter, openai_compat, ollama, gemini
    ///    - `BASE_URL`: endpoint URL (defaults based on type)
    ///    - `MODEL`: model name (defaults based on type)
    ///    - `API_KEY`: authentication key (optional for openai_compat / ollama)
    ///    - `PRIORITY`: fallback order, lower = higher priority (default: 10)
    ///    - `EXTRA_HEADERS`: JSON object of additional HTTP headers
    fn parse_llm_providers() -> Vec<LlmProvider> {
        Self::parse_llm_providers_from_iter(env::vars())
    }

    /// Parse LLM providers from an arbitrary key-value iterator (for testing).
    pub fn parse_llm_providers_from_iter<I>(vars: I) -> Vec<LlmProvider>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        const LLM_PROVIDER_FIELDS: &[&str] = &[
            "_EXTRA_HEADERS",
            "_BASE_URL",
            "_PRIORITY",
            "_API_KEY",
            "_MODEL",
            "_TYPE",
        ];

        let env_map: HashMap<String, String> = vars.into_iter().collect();
        let lookup_non_empty =
            |key: &str| env_map.get(key).filter(|v| !v.trim().is_empty()).cloned();
        let lookup_or =
            |key: &str, default: &str| lookup_non_empty(key).unwrap_or_else(|| default.to_string());

        let mut providers = Vec::new();

        // Anthropic/Claude (priority 1)
        if let Some(api_key) = lookup_non_empty("ANTHROPIC_API_KEY") {
            providers.push(LlmProvider {
                name: "anthropic".to_string(),
                provider_type: None,
                base_url: "https://api.anthropic.com/v1".to_string(),
                model: lookup_or("ANTHROPIC_MODEL", "claude-3-5-haiku-20241022"),
                api_key,
                priority: 1,
                extra_headers: None,
            });
        }

        // OpenRouter (priority 2) - disable with OPENROUTER_LLM_ENABLED=false
        if let Some(api_key) = lookup_non_empty("OPENROUTER_API_KEY") {
            let enabled = lookup_non_empty("OPENROUTER_LLM_ENABLED")
                .map(|v| v.trim().to_lowercase() != "false")
                .unwrap_or(true);
            if enabled {
                providers.push(LlmProvider {
                    name: "openrouter".to_string(),
                    provider_type: None,
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    model: lookup_or("OPENROUTER_MODEL", "meta-llama/llama-3-8b-instruct:free"),
                    api_key,
                    priority: 2,
                    extra_headers: None,
                });
            }
        }

        // OpenAI (priority 3)
        if let Some(api_key) = lookup_non_empty("OPENAI_API_KEY") {
            providers.push(LlmProvider {
                name: "openai".to_string(),
                provider_type: None,
                base_url: "https://api.openai.com/v1".to_string(),
                model: lookup_or("OPENAI_MODEL", "gpt-4o-mini"),
                api_key,
                priority: 3,
                extra_headers: None,
            });
        }

        // OpenAI-compatible / generic v1 endpoint (priority 4)
        // Works with CLI Proxy API, LiteLLM, LocalAI, vLLM, etc.
        if let Some(base_url) = lookup_non_empty("OPENAI_COMPAT_BASE_URL") {
            let api_key = lookup_non_empty("OPENAI_COMPAT_API_KEY").unwrap_or_default();
            let priority = lookup_or("OPENAI_COMPAT_PRIORITY", "4")
                .parse()
                .unwrap_or(4);
            let extra_headers = lookup_non_empty("OPENAI_COMPAT_EXTRA_HEADERS")
                .and_then(|v| serde_json::from_str(&v).ok());
            providers.push(LlmProvider {
                name: "openai_compat".to_string(),
                provider_type: Some("openai_compat".to_string()),
                base_url: base_url.trim().to_string(),
                model: lookup_or("OPENAI_COMPAT_MODEL", "default"),
                api_key,
                priority,
                extra_headers,
            });
        }

        // Dynamic providers: LLM_PROVIDER_{LABEL}_{FIELD}
        // Match known field suffixes so labels may contain underscores
        // (e.g. LLM_PROVIDER_PLAYER_ONE_TYPE -> label "player_one").
        let mut label_names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut label_has_non_empty: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();

        for (key, value) in &env_map {
            let Some(rest) = key.strip_prefix("LLM_PROVIDER_") else {
                continue;
            };
            let matched_label = LLM_PROVIDER_FIELDS
                .iter()
                .find_map(|suffix| rest.strip_suffix(suffix))
                .filter(|label| {
                    !label.is_empty() && !label.starts_with('_') && !label.ends_with('_')
                });

            match matched_label {
                Some(raw_label) => {
                    let label = raw_label.to_lowercase();
                    label_names.insert(label.clone());
                    if !value.trim().is_empty() {
                        label_has_non_empty.insert(label);
                    }
                }
                None => {
                    if !value.trim().is_empty() {
                        tracing::warn!(
                            env_var = %key,
                            known_fields = ?LLM_PROVIDER_FIELDS,
                            "Ignoring unrecognised LLM_PROVIDER_* variable (unknown field suffix)"
                        );
                    }
                }
            }
        }

        for label in label_names {
            let prefix = format!("LLM_PROVIDER_{}_", label.to_uppercase());

            let Some(provider_type) =
                lookup_non_empty(&format!("{}TYPE", prefix)).map(|t| t.trim().to_lowercase())
            else {
                if label_has_non_empty.contains(&label) {
                    tracing::warn!(
                        label = %label,
                        missing_var = %format!("{}TYPE", prefix),
                        "Skipping incomplete LLM provider: required TYPE variable is missing or empty"
                    );
                }
                continue;
            };

            let default_base_url = match provider_type.as_str() {
                "gemini" => "https://generativelanguage.googleapis.com/v1beta",
                "anthropic" => "https://api.anthropic.com/v1",
                "openrouter" => "https://openrouter.ai/api/v1",
                "openai" => "https://api.openai.com/v1",
                "ollama" => "http://localhost:11434/v1",
                _ => "", // openai_compat and others: must provide BASE_URL
            };

            let base_url = lookup_non_empty(&format!("{}BASE_URL", prefix))
                .map(|u| u.trim().to_string())
                .unwrap_or_else(|| default_base_url.to_string());

            if base_url.is_empty() {
                tracing::warn!(
                    label = %label,
                    provider_type = %provider_type,
                    missing_var = %format!("{}BASE_URL", prefix),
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

            let model = lookup_or(&format!("{}MODEL", prefix), default_model);

            let api_key = lookup_non_empty(&format!("{}API_KEY", prefix)).unwrap_or_default();

            let priority: u8 = lookup_non_empty(&format!("{}PRIORITY", prefix))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(10);

            let extra_headers =
                lookup_non_empty(&format!("{}EXTRA_HEADERS", prefix)).and_then(|v| {
                    match serde_json::from_str(&v) {
                        Ok(headers) => Some(headers),
                        Err(err) => {
                            tracing::warn!(
                                label = %label,
                                env_var = %format!("{}EXTRA_HEADERS", prefix),
                                error = %err,
                                "Ignoring invalid JSON in LLM provider EXTRA_HEADERS"
                            );
                            None
                        }
                    }
                });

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
        let lookup_non_empty = |key: &str| lookup(key).filter(|v| !v.trim().is_empty());
        let lookup_or =
            |key: &str, default: &str| lookup_non_empty(key).unwrap_or_else(|| default.to_string());
        let mut providers = Vec::new();

        // Gemini embeddings (priority 1 - free tier, good quality)
        if let Some(api_key) = lookup_non_empty("GOOGLE_API_KEY") {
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
        if let Some(api_key) = lookup_non_empty("OPENAI_API_KEY") {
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
        if let Some(api_key) = lookup_non_empty("OPENROUTER_API_KEY") {
            let enabled = lookup_non_empty("OPENROUTER_EMBEDDING_ENABLED")
                .map(|v| v.trim().to_lowercase() != "false")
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
        if let Some(ollama_url) = lookup_non_empty("OLLAMA_URL") {
            let priority = lookup_or("OLLAMA_PRIORITY", "10").parse().unwrap_or(10);
            let search_priority = lookup_or("OLLAMA_SEARCH_PRIORITY", "1")
                .parse()
                .unwrap_or(1);
            providers.push(EmbeddingProvider {
                name: "ollama".to_string(),
                base_url: ollama_url.trim().to_string(),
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
pub fn parse_gemini_embedding_base_url(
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
        || parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("localhost"));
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

/// Default `RUST_LOG` filter when unset, matching the Dockerfile so
/// `tower_http` debug request logging does not write `?token=` values to logs.
pub const DEFAULT_RUST_LOG: &str = "fold=info,tower_http=info";

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

/// Trim leading and trailing whitespace and surrounding `"` / `'` quote marks
/// (which Docker `--env-file` and Compose list syntax can pass verbatim).
///
/// Used only to decide blankness and check known-public key refusal; non-blank
/// values themselves are kept unchanged.
pub(crate) fn trim_setting_wrappers(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'')
}

/// Return `true` when an environment setting is effectively blank after
/// trimming whitespace and surrounding quote marks (`""`, `''`, `" "`, etc.).
pub(crate) fn is_blank_setting(value: &str) -> bool {
    trim_setting_wrappers(value).is_empty()
}

/// Treat missing, empty, whitespace-only, or quoted-blank values as unset.
fn non_blank_value(raw: Option<String>) -> Option<String> {
    raw.filter(|value| !is_blank_setting(value))
}

fn env_non_blank(key: &str) -> Option<String> {
    non_blank_value(env::var(key).ok())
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

    fn job_history(values: &[(&str, &str)]) -> (Option<u32>, Option<u32>) {
        let values: HashMap<&str, &str> = values.iter().copied().collect();
        let config = JobHistoryConfig::from_lookup(|key| values.get(key).map(ToString::to_string));
        (config.retention_days, config.failed_retention_days)
    }

    #[test]
    fn job_history_defaults_to_14_days_and_30_for_failures() {
        assert_eq!(job_history(&[]), (Some(14), Some(30)));
        // Compose passes an unset variable on as an empty one.
        assert_eq!(
            job_history(&[
                ("JOB_HISTORY_RETENTION_DAYS", ""),
                ("JOB_HISTORY_FAILED_RETENTION_DAYS", "\"\""),
            ]),
            (Some(14), Some(30))
        );
    }

    #[test]
    fn job_history_failures_are_never_kept_shorter_unless_asked() {
        let days = "JOB_HISTORY_RETENTION_DAYS";
        let failed = "JOB_HISTORY_FAILED_RETENTION_DAYS";
        assert_eq!(job_history(&[(days, "3")]), (Some(3), Some(30)));
        assert_eq!(job_history(&[(days, "90")]), (Some(90), Some(90)));
        assert_eq!(
            job_history(&[(days, "90"), (failed, "7")]),
            (Some(90), Some(7))
        );
    }

    #[test]
    fn job_history_zero_turns_deletion_off() {
        let days = "JOB_HISTORY_RETENTION_DAYS";
        let failed = "JOB_HISTORY_FAILED_RETENTION_DAYS";
        assert_eq!(job_history(&[(days, "0")]), (None, None));
        assert_eq!(job_history(&[(failed, "0")]), (Some(14), None));
        assert_eq!(
            job_history(&[(days, "0"), (failed, "30")]),
            (None, Some(30))
        );
        assert!(JobHistoryConfig {
            retention_days: None,
            failed_retention_days: None,
        }
        .is_off());
    }

    #[test]
    fn job_history_keeps_everything_when_the_age_is_not_a_number() {
        for value in ["14d", "-1", "never", "1.5", "99999999999"] {
            assert_eq!(
                job_history(&[("JOB_HISTORY_RETENTION_DAYS", value)]),
                (None, None),
                "{value} must not delete anything"
            );
        }
        assert_eq!(
            job_history(&[("JOB_HISTORY_RETENTION_DAYS", " '7' ")]),
            (Some(7), Some(30))
        );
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
            ("AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS".into(), "true".into()),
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
            ("AUTH_PROVIDER_GITLAB_ALLOW_NEW_USERS".into(), "true".into()),
            ("AUTH_PROVIDER_GITLAB_ENABLED".into(), "0".into()),
        ];

        let providers = Config::parse_auth_providers_from_iter(vars);
        assert!(!providers["corp"].allow_new_users);
        assert!(providers["corp"].enabled);
        assert!(providers["gitlab"].allow_new_users);
        assert!(!providers["gitlab"].enabled);
    }

    #[test]
    fn empty_embedding_env_vars_count_as_unset() {
        let values = HashMap::from([
            ("GOOGLE_API_KEY", ""),
            ("OPENAI_API_KEY", "   "),
            ("OPENROUTER_API_KEY", ""),
            ("OLLAMA_URL", "  "),
            ("GEMINI_EMBEDDING_MODEL", ""),
            ("OLLAMA_EMBEDDING_MODEL", ""),
        ]);
        let cfg =
            Config::parse_embedding_config_from_lookup(|k| values.get(k).map(ToString::to_string));
        assert!(
            cfg.providers.is_empty(),
            "empty env vars must not seed placeholder embedding providers"
        );
        assert_eq!(cfg.dimension, 768);

        // Blank model override still falls back to default model when key is set
        let values_with_key = HashMap::from([
            ("GOOGLE_API_KEY", "real-key"),
            ("GEMINI_EMBEDDING_MODEL", "  "),
            ("OPENROUTER_API_KEY", ""),
        ]);
        let cfg = Config::parse_embedding_config_from_lookup(|k| {
            values_with_key.get(k).map(ToString::to_string)
        });
        assert_eq!(cfg.providers.len(), 1);
        assert_eq!(cfg.providers[0].name, "gemini");
        assert_eq!(cfg.providers[0].model, "gemini-embedding-001");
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
    fn llm_provider_labels_with_underscores_are_parsed_by_known_suffixes() {
        let vars = vec![
            (
                "LLM_PROVIDER_PLAYER_ONE_TYPE".into(),
                "openai_compat".into(),
            ),
            (
                "LLM_PROVIDER_PLAYER_ONE_BASE_URL".into(),
                "http://gateway:18789/v1".into(),
            ),
            ("LLM_PROVIDER_PLAYER_ONE_MODEL".into(), "default".into()),
            ("LLM_PROVIDER_PLAYER_ONE_API_KEY".into(), "p1-secret".into()),
            ("LLM_PROVIDER_PLAYER_ONE_PRIORITY".into(), "5".into()),
            (
                "LLM_PROVIDER_PLAYER_ONE_EXTRA_HEADERS".into(),
                r#"{"X-Route":"primary"}"#.into(),
            ),
            ("LLM_PROVIDER_MY_LOCAL_OLLAMA_TYPE".into(), "ollama".into()),
            (
                "LLM_PROVIDER_MY_LOCAL_OLLAMA_MODEL".into(),
                "qwen2.5:1.5b".into(),
            ),
            // Unknown suffix and incomplete provider must be ignored cleanly
            ("LLM_PROVIDER_BROKEN_URL".into(), "http://bad".into()),
            (
                "LLM_PROVIDER_MISSING_TYPE_BASE_URL".into(),
                "http://no-type".into(),
            ),
            // Empty legacy vars must count as unset
            ("OPENROUTER_API_KEY".into(), "".into()),
            ("ANTHROPIC_API_KEY".into(), "   ".into()),
        ];

        let providers = Config::parse_llm_providers_from_iter(vars);
        assert_eq!(providers.len(), 2);

        let p1 = &providers[0];
        assert_eq!(p1.name, "player_one");
        assert_eq!(p1.provider_type.as_deref(), Some("openai_compat"));
        assert_eq!(p1.base_url, "http://gateway:18789/v1");
        assert_eq!(p1.model, "default");
        assert_eq!(p1.api_key, "p1-secret");
        assert_eq!(p1.priority, 5);
        assert_eq!(
            p1.extra_headers
                .as_ref()
                .and_then(|h| h.get("X-Route"))
                .map(String::as_str),
            Some("primary")
        );

        let ollama = &providers[1];
        assert_eq!(ollama.name, "my_local_ollama");
        assert_eq!(ollama.provider_type.as_deref(), Some("ollama"));
        assert_eq!(ollama.base_url, "http://localhost:11434/v1");
        assert_eq!(ollama.model, "qwen2.5:1.5b");
        assert_eq!(ollama.priority, 10);
    }

    #[test]
    fn arc_exact_llm_provider_env_stays_at_default_summary_concurrency_6() {
        let vars = vec![
            ("LLM_PROVIDER_ARC_TYPE".into(), "openai_compat".into()),
            (
                "LLM_PROVIDER_ARC_BASE_URL".into(),
                "http://gateway:18789/v1".into(),
            ),
        ];
        let providers = Config::parse_llm_providers_from_iter(vars);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].name, "arc");
        assert!(!all_llm_providers_local(&providers));
        let indexing = IndexingConfig::from_lookup_with_options(
            |_| None,
            false,
            all_llm_providers_local(&providers),
        );
        assert_eq!(indexing.chunk_summary_concurrency, 6);
    }

    #[test]
    fn llm_request_timeout_secs_defaults_to_120_and_honours_positive_override() {
        assert_eq!(parse_llm_request_timeout_secs_from_lookup(|_| None), 120);
        for blank_or_invalid in ["", "   ", "0", "-5", "abc"] {
            let v = HashMap::from([("LLM_REQUEST_TIMEOUT_SECS", blank_or_invalid)]);
            assert_eq!(
                parse_llm_request_timeout_secs_from_lookup(|k| v.get(k).map(ToString::to_string)),
                120,
                "value {blank_or_invalid:?} should fall back to 120"
            );
        }
        let v = HashMap::from([("LLM_REQUEST_TIMEOUT_SECS", "300")]);
        assert_eq!(
            parse_llm_request_timeout_secs_from_lookup(|k| v.get(k).map(ToString::to_string)),
            300
        );
    }

    #[test]
    fn local_llm_provider_test_is_literal_without_dns() {
        // Local providers: ollama type or literal localhost / loopback IP
        assert!(is_local_llm_provider("ollama", "http://ollama:11434/v1"));
        assert!(is_local_llm_provider("OLLAMA", "http://remote-host:11434"));
        assert!(is_local_llm_provider(
            "openai_compat",
            "http://localhost:11434/v1"
        ));
        assert!(is_local_llm_provider(
            "openai_compat",
            "http://LOCALHOST:8080/v1"
        ));
        assert!(is_local_llm_provider(
            "openai_compat",
            "http://127.0.0.1:11434/v1"
        ));
        assert!(is_local_llm_provider(
            "openai_compat",
            "http://127.0.1.5:8080/v1"
        ));
        assert!(is_local_llm_provider(
            "openai_compat",
            "http://[::1]:11434/v1"
        ));

        // Non-local providers: container hostnames, private IP literals, remote URLs
        assert!(!is_local_llm_provider(
            "openai_compat",
            "http://gateway:18789/v1"
        ));
        assert!(!is_local_llm_provider(
            "openai_compat",
            "http://10.0.0.5:11434/v1"
        ));
        assert!(!is_local_llm_provider(
            "openai_compat",
            "http://172.17.0.1:11434/v1"
        ));
        assert!(!is_local_llm_provider(
            "openai_compat",
            "http://192.168.1.10:11434/v1"
        ));
        assert!(!is_local_llm_provider(
            "openai_compat",
            "http://localhost.localdomain:11434/v1"
        ));
        assert!(!is_local_llm_provider(
            "openrouter",
            "https://openrouter.ai/api/v1"
        ));
    }

    #[test]
    fn chunk_summary_concurrency_defaults_to_1_only_when_all_llm_providers_are_local() {
        // All local + unset -> 1
        let cfg = IndexingConfig::from_lookup_with_options(|_| None, false, true);
        assert_eq!(cfg.chunk_summary_concurrency, 1);
        assert!(!cfg.chunk_summary_concurrency_explicit);
        assert_eq!(cfg.effective_chunk_summary_concurrency(true), 1);
        assert_eq!(cfg.effective_chunk_summary_concurrency(false), 6);

        // Explicit value always wins even when all providers are local
        let values = HashMap::from([("CHUNK_SUMMARY_CONCURRENCY", "4")]);
        let explicit = IndexingConfig::from_lookup_with_options(
            |k| values.get(k).map(ToString::to_string),
            false,
            true,
        );
        assert_eq!(explicit.chunk_summary_concurrency, 4);
        assert!(explicit.chunk_summary_concurrency_explicit);
        assert_eq!(explicit.effective_chunk_summary_concurrency(true), 4);

        // Empty CHUNK_SUMMARY_CONCURRENCY counts as unset
        let empty = HashMap::from([("CHUNK_SUMMARY_CONCURRENCY", "")]);
        let empty_cfg = IndexingConfig::from_lookup_with_options(
            |k| empty.get(k).map(ToString::to_string),
            false,
            true,
        );
        assert_eq!(empty_cfg.chunk_summary_concurrency, 1);
        assert!(!empty_cfg.chunk_summary_concurrency_explicit);

        // Empty provider list -> not local -> default 6
        assert!(!all_llm_providers_local(&[]));

        // Mixed local + remote -> not all local -> default 6
        let mixed = vec![
            LlmProvider {
                name: "local".into(),
                provider_type: Some("ollama".into()),
                base_url: "http://localhost:11434/v1".into(),
                model: "qwen2.5:1.5b".into(),
                api_key: String::new(),
                priority: 1,
                extra_headers: None,
            },
            LlmProvider {
                name: "openrouter".into(),
                provider_type: Some("openrouter".into()),
                base_url: "https://openrouter.ai/api/v1".into(),
                model: "anthropic/claude-haiku-4.5".into(),
                api_key: "sk-test".into(),
                priority: 2,
                extra_headers: None,
            },
        ];
        assert!(!all_llm_providers_local(&mixed));

        // Pin Arc's exact gateway provider: container hostname is NOT local -> stays at 6
        let arc_provider = vec![LlmProvider {
            name: "arc".into(),
            provider_type: Some("openai_compat".into()),
            base_url: "http://gateway:18789/v1".into(),
            model: "default".into(),
            api_key: "token".into(),
            priority: 10,
            extra_headers: None,
        }];
        assert!(!all_llm_providers_local(&arc_provider));
        let arc_indexing = IndexingConfig::from_lookup_with_options(
            |_| None,
            false,
            all_llm_providers_local(&arc_provider),
        );
        assert_eq!(arc_indexing.chunk_summary_concurrency, 6);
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

    #[test]
    fn non_blank_env_treats_blank_and_whitespace_as_unset() {
        for blank in [
            None,
            Some(""),
            Some("   "),
            Some("\n"),
            Some(" \r\n\t "),
            Some("\"\""),
            Some("''"),
            Some("\" \""),
        ] {
            assert_eq!(
                non_blank_value(blank.map(ToString::to_string)),
                None,
                "expected {blank:?} to count as unset"
            );
        }
        assert_eq!(
            non_blank_value(Some("fold_abc12345_secret".to_string())).as_deref(),
            Some("fold_abc12345_secret")
        );
        // Non-blank values with stray whitespace are preserved so downstream checks
        // (such as known-public key detection) still see them.
        assert_eq!(
            non_blank_value(Some("fold_abc12345_secret\n".to_string())).as_deref(),
            Some("fold_abc12345_secret\n")
        );
    }

    #[test]
    fn default_rust_log_matches_dockerfile_info_level() {
        assert_eq!(DEFAULT_RUST_LOG, "fold=info,tower_http=info");
        assert!(!DEFAULT_RUST_LOG.contains("debug"));
    }
}
