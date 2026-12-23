//! Project model for organizing memories.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[cfg(feature = "sqlx")]
use sqlx::FromRow;

use crate::new_id;

// ============================================================================
// Project Member Access Control
// ============================================================================

/// Role for project-level access control.
/// - Owner: Full access (set via project.owner field, not this table)
/// - Member: Read + Write access
/// - Viewer: Read-only access
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProjectRole {
    Member,
    #[default]
    Viewer,
}

impl ProjectRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProjectRole::Member => "member",
            ProjectRole::Viewer => "viewer",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "member" => Some(ProjectRole::Member),
            "viewer" => Some(ProjectRole::Viewer),
            _ => None,
        }
    }

    /// Check if this role can write (create/update/delete memories)
    pub fn can_write(&self) -> bool {
        matches!(self, ProjectRole::Member)
    }

    /// Check if this role can read
    pub fn can_read(&self) -> bool {
        true // Both roles can read
    }
}

/// A user's membership in a project with their role.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(FromRow))]
#[serde(rename_all = "snake_case")]
pub struct ProjectMember {
    pub user_id: String,
    pub project_id: String,
    pub role: String,
    pub added_by: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl ProjectMember {
    pub fn new(
        user_id: String,
        project_id: String,
        role: ProjectRole,
        added_by: Option<String>,
    ) -> Self {
        Self {
            user_id,
            project_id,
            role: role.as_str().to_string(),
            added_by,
            created_at: Utc::now(),
        }
    }

    pub fn get_role(&self) -> Option<ProjectRole> {
        ProjectRole::from_str(&self.role)
    }

    pub fn can_write(&self) -> bool {
        self.get_role().map(|r| r.can_write()).unwrap_or(false)
    }

    pub fn can_read(&self) -> bool {
        true
    }
}

// ============================================================================
// Git Provider
// ============================================================================

/// Git provider type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitProvider {
    GitHub,
    GitLab,
}

impl GitProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            GitProvider::GitHub => "github",
            GitProvider::GitLab => "gitlab",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "github" => Some(GitProvider::GitHub),
            "gitlab" => Some(GitProvider::GitLab),
            _ => None,
        }
    }
}

// ============================================================================
// Meta Storage Type
// ============================================================================

/// Meta storage location type.
/// Currently only Internal is supported - content is stored in the fold/ directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MetaStorageType {
    /// Store in fold/ directory (default, always enabled)
    #[default]
    Internal,
    // External storage is disabled for now
    // External,
}

impl MetaStorageType {
    pub fn as_str(&self) -> &'static str {
        match self {
            MetaStorageType::Internal => "internal",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "internal" => Some(MetaStorageType::Internal),
            // "external" is no longer supported
            _ => Some(MetaStorageType::Internal), // Default to internal
        }
    }
}

/// Request model for creating a project
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ProjectCreate {
    pub name: String,
    pub description: Option<String>,

    #[serde(default = "default_index_patterns")]
    pub index_patterns: Vec<String>,
    #[serde(default = "default_ignore_patterns")]
    pub ignore_patterns: Vec<String>,

    // Team settings
    #[serde(default)]
    pub team_members: Vec<String>,

    // Custom metadata
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,

    // Meta storage configuration
    #[serde(default)]
    pub meta_storage_type: MetaStorageType,
    pub meta_path: Option<String>,
    pub meta_source_id: Option<String>,
    pub meta_source_config: Option<serde_json::Value>,
}

/// Default include patterns: index all files (subject to safety ignores).
fn default_index_patterns() -> Vec<String> {
    vec!["**/*".to_string()]
}

/// Default user-configured exclude patterns: none.
/// Safety ignores are always applied separately via `effective_ignore_patterns()`.
fn default_ignore_patterns() -> Vec<String> {
    vec![]
}

/// Built-in patterns for secrets and key material: certificates, private
/// keys, credential stores and environment files.
///
/// They are part of the safety ignores, so no project setting can admit
/// them, and unlike every other pattern they match regardless of case
/// (`server.PEM`, `ID_RSA`, `.ENV`): the matcher in fold-core checks
/// [`is_secret_pattern`]. Like every safety pattern, a `*` in them never
/// crosses a `/` (see [`is_safety_pattern`]). They name files narrowly, by
/// extension or exact name, rather than by words such as "secret" or
/// endings such as `_rsa` that ordinary files also have.
pub const SECRET_IGNORE_PATTERNS: &[&str] = &[
    // Certificates, private keys, and credential stores
    "**/*.key",
    "**/*.pem",
    "**/*.crt",
    "**/*.cer",
    "**/*.der",
    "**/*.csr",
    "**/*.p7b",
    "**/*.p7c",
    "**/*.p8",
    "**/*.p12",
    "**/*.pfx",
    "**/*.ppk",
    "**/*.pvk",
    "**/*.snk",
    "**/*.jks",
    "**/*.keystore",
    "**/*.kdb",
    "**/*.kdbx",
    "**/*.gpg",
    "**/*.pgp",
    // ASCII-armoured exports: only private keys. A bare `.asc` is as often a
    // public key, a signature or an AsciiDoc page.
    "**/*private*.asc",
    "**/*secret*.asc",
    "**/*privkey*.asc",
    "**/*.key.asc",
    // SSH private keys under their default names. A custom name such as
    // `deploy_rsa` cannot be told from a script called `sign_rsa`; those
    // keys are covered when they sit in `.ssh` or another dot directory.
    "**/id_rsa",
    "**/id_dsa",
    "**/id_ecdsa",
    "**/id_ed25519",
    "**/id_ecdsa_sk",
    "**/id_ed25519_sk",
    "**/id_xmss",
    // Environment files: `.env` and every `.env.*` or `.envrc` variant,
    // and `name.env`. Templates are excepted (see is_env_template).
    "**/.env",
    "**/.env*",
    "**/*.env",
    // Cloud and infrastructure credentials
    "**/credentials.json",
    "**/service-account*.json",
    "**/service_account*.json",
    "**/aws/credentials",
    "**/*.tfstate",
    "**/*.tfstate.*",
    "**/*.tfvars",
    "**/*.tfvars.json",
    "**/secrets.yaml",
    "**/secrets.yml",
    // Credential dotfiles (#52). Listed explicitly even though the
    // default dotfile exclude layer would normally catch them: safety
    // ignores cannot be overridden, while the dotfile layer can be.
    "**/.npmrc",
    "**/.netrc",
    "**/.pgpass",
    "**/.git-credentials",
    "**/.pypirc",
    "**/.dockercfg",
    "**/.htpasswd",
];

/// The environment-file patterns among [`SECRET_IGNORE_PATTERNS`]: the
/// only ones the template exception ([`is_env_template`]) applies to.
pub const ENV_FILE_PATTERNS: &[&str] = &["**/.env", "**/.env*", "**/*.env"];

/// Words that mark an environment file as a template a developer fills in
/// (`.env.example`, `sample.env`, `.env.production.example`): it lists
/// variable names, not values.
pub const ENV_TEMPLATE_WORDS: &[&str] = &["example", "sample", "template", "dist"];

/// True for a pattern from [`SECRET_IGNORE_PATTERNS`], which matches
/// regardless of case.
pub fn is_secret_pattern(pattern: &str) -> bool {
    SECRET_IGNORE_PATTERNS.contains(&pattern)
}

/// True for a pattern from [`ENV_FILE_PATTERNS`].
pub fn is_env_file_pattern(pattern: &str) -> bool {
    ENV_FILE_PATTERNS.contains(&pattern)
}

/// True for a built-in safety pattern ([`safety_ignore_patterns`]). The
/// matcher in fold-core never lets a `*` in one cross a `/`, so
/// `**/service-account*.json` cannot reach into
/// `charts/service-accounts/values.json`. User patterns keep glob's
/// default, where it can.
pub fn is_safety_pattern(pattern: &str) -> bool {
    static PATTERNS: std::sync::OnceLock<std::collections::HashSet<String>> =
        std::sync::OnceLock::new();
    PATTERNS
        .get_or_init(|| safety_ignore_patterns().into_iter().collect())
        .contains(pattern)
}

/// True when `rel_path` names an environment-file template: its file name,
/// split at `.`, `-` and `_`, holds one of [`ENV_TEMPLATE_WORDS`], compared
/// without regard to case. A name ending in `.local` is a local override
/// holding real values, never a template (`.env.example.local`). A project
/// that includes templates explicitly keeps them; the default dotfile
/// layer still leaves dot-named ones out otherwise.
pub fn is_env_template(rel_path: &str) -> bool {
    let name = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .to_ascii_lowercase();
    !name.ends_with(".local")
        && name
            .split(['.', '-', '_'])
            .any(|part| ENV_TEMPLATE_WORDS.contains(&part))
}

/// Safety ignore patterns that ALWAYS apply, even when the user provides custom excludes.
/// These prevent indexing of generated content, dependencies, and sensitive key material
/// (the last in [`SECRET_IGNORE_PATTERNS`]).
pub fn safety_ignore_patterns() -> Vec<String> {
    vec![
        // Hidden directories (dot-prefixed)
        "**/.*/**",
        // Package managers / dependencies
        "**/node_modules/**",
        "**/bower_components/**",
        "**/jspm_packages/**",
        "**/.pnpm-store/**",
        "**/vendor/**",
        // Build output
        "**/dist/**",
        "**/build/**",
        "**/out/**",
        "**/output/**",
        "**/target/**",
        "**/bin/**",
        "**/obj/**",
        "**/Debug/**",
        "**/Release/**",
        "**/x64/**",
        "**/x86/**",
        // Python
        "**/__pycache__/**",
        "**/*.egg-info/**",
        "**/venv/**",
        "**/env/**",
        "**/.venv/**",
        // Java / JVM
        "**/.gradle/**",
        "**/.m2/**",
        "**/.mvn/**",
        // Dependencies installed under a `packages` folder. The folder itself
        // is not skipped: monorepos keep their own source there.
        // - NuGet's `packages/<Name>.<version>/`, e.g. `Some.Library.1.2.3`
        "**/packages/*.[0-9]*.[0-9]*.[0-9]*/**",
        // - Python packages installed inside one of the monorepo's packages
        "**/packages/**/site-packages/**",
        // Coverage and test output
        "**/coverage/**",
        "**/htmlcov/**",
        "**/.nyc_output/**",
        "**/test-results/**",
        // Terraform / IaC
        "**/.terraform/**",
        // Temp / cache
        "**/tmp/**",
        "**/temp/**",
        "**/cache/**",
        "**/.cache/**",
        // Generated/minified code
        "**/*.min.js",
        "**/*.min.css",
        "**/*.generated.*",
        "**/*.g.cs",
        "**/*.designer.cs",
        // Type declaration stubs (rarely useful for semantic search)
        "**/*.d.ts",
        "**/*.d.mts",
        "**/*.d.cts",
        // Images
        "**/*.png",
        "**/*.jpg",
        "**/*.jpeg",
        "**/*.gif",
        "**/*.bmp",
        "**/*.ico",
        "**/*.webp",
        "**/*.svg",
        "**/*.tiff",
        "**/*.tif",
        "**/*.avif",
        "**/*.heic",
        "**/*.heif",
        "**/*.jxl",
        "**/*.raw",
        "**/*.cr2",
        "**/*.nef",
        "**/*.arw",
        "**/*.dng",
        "**/*.orf",
        "**/*.rw2",
        "**/*.pef",
        "**/*.sr2",
        "**/*.raf",
        "**/*.psd",
        "**/*.ai",
        "**/*.eps",
        "**/*.exr",
        "**/*.hdr",
        "**/*.tga",
        "**/*.pcx",
        "**/*.pbm",
        "**/*.pgm",
        "**/*.ppm",
        "**/*.qoi",
        // Executables, libraries, and debug symbols
        "**/*.exe",
        "**/*.dll",
        "**/*.so",
        "**/*.dylib",
        "**/*.bin",
        "**/*.o",
        "**/*.a",
        "**/*.lib",
        "**/*.class",
        "**/*.pyc",
        "**/*.pyo",
        "**/*.pdb",
        // Archives and packages
        "**/*.zip",
        "**/*.tar",
        "**/*.gz",
        "**/*.bz2",
        "**/*.xz",
        "**/*.7z",
        "**/*.rar",
        "**/*.jar",
        "**/*.war",
        "**/*.whl",
        "**/*.egg",
        // Installers
        "**/*.msi",
        "**/*.dmg",
        "**/*.AppImage",
        "**/*.deb",
        "**/*.rpm",
        // Audio
        "**/*.mp3",
        "**/*.wav",
        "**/*.flac",
        "**/*.ogg",
        "**/*.aac",
        "**/*.m4a",
        "**/*.wma",
        "**/*.aiff",
        "**/*.aif",
        "**/*.opus",
        "**/*.mid",
        "**/*.midi",
        // Video
        "**/*.mp4",
        "**/*.avi",
        "**/*.mov",
        "**/*.mkv",
        "**/*.webm",
        "**/*.wmv",
        "**/*.flv",
        "**/*.m4v",
        "**/*.mpg",
        "**/*.mpeg",
        "**/*.3gp",
        "**/*.3g2",
        "**/*.m2ts",
        "**/*.vob",
        "**/*.ogv",
        // Fonts
        "**/*.woff",
        "**/*.woff2",
        "**/*.ttf",
        "**/*.otf",
        "**/*.eot",
        // Data / binary blobs
        "**/*.pdf",
        "**/*.doc",
        "**/*.docx",
        "**/*.xls",
        "**/*.xlsx",
        "**/*.ppt",
        "**/*.pptx",
        "**/*.sqlite",
        "**/*.db",
        "**/*.wasm",
        // Office backup, auto-recovery, and lock files (binary; observed
        // slipping through as *.wbk in synced Google Drive trees, #41)
        "**/*.wbk",
        "**/*.xlk",
        "**/*.asd",
        "**/~$*",
        // Source maps (large, generated)
        "**/*.map",
        // OS junk
        "**/.DS_Store",
        "**/Thumbs.db",
        "**/desktop.ini",
        // Lock files (large, auto-generated)
        "**/package-lock.json",
        "**/yarn.lock",
        "**/pnpm-lock.yaml",
        "**/Cargo.lock",
        "**/composer.lock",
        "**/Gemfile.lock",
        "**/poetry.lock",
    ]
    .into_iter()
    .chain(SECRET_IGNORE_PATTERNS.iter().copied())
    .map(String::from)
    .collect()
}

impl Default for ProjectCreate {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: None,
            index_patterns: default_index_patterns(),
            ignore_patterns: default_ignore_patterns(),
            team_members: Vec::new(),
            metadata: HashMap::new(),
            meta_storage_type: MetaStorageType::default(),
            meta_path: None,
            meta_source_id: None,
            meta_source_config: None,
        }
    }
}

/// Statistics for a project
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ProjectStats {
    pub total_memories: i64,
    pub memories_by_type: HashMap<String, i64>,
    pub indexed_files: i64,
    /// Files the indexer saw but skipped (no indexable content).
    pub files_skipped: i64,
    /// Skipped-file counts keyed by reason ("tiny_file", "no_chunks").
    pub skipped_by_reason: HashMap<String, i64>,
    pub last_indexed: Option<DateTime<Utc>>,
    pub active_team_members: i64,
    pub last_activity: Option<DateTime<Utc>>,
    pub total_commits: i64,
    pub total_links: i64,
}

/// A project containing related memories
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(FromRow))]
#[serde(rename_all = "snake_case")]
pub struct Project {
    pub id: String,
    /// URL-safe identifier
    pub slug: String,
    pub name: String,
    pub description: Option<String>,

    /// Root path for project files (required - where fold/ lives)
    pub root_path: Option<String>,

    /// JSON array of glob patterns
    pub index_patterns: Option<String>,
    /// JSON array of glob patterns
    pub ignore_patterns: Option<String>,

    // Team
    /// JSON array of usernames
    pub team_members: Option<String>,
    pub owner: Option<String>,

    // Custom metadata as JSON
    pub metadata: Option<String>,

    // Meta storage configuration (uses existing schema fields)
    /// Whether metadata repo sync is enabled
    pub metadata_repo_enabled: bool,
    /// 'separate' (external repo) or 'in_repo' (path in main repo)
    pub metadata_repo_mode: Option<String>,
    /// Provider type: 'github', 'gitlab', 'google-drive', etc.
    pub metadata_repo_provider: Option<String>,
    /// For separate mode: repo owner
    pub metadata_repo_owner: Option<String>,
    /// For separate mode: repo name
    pub metadata_repo_name: Option<String>,
    /// For separate mode: branch
    pub metadata_repo_branch: Option<String>,
    /// Encrypted access token
    pub metadata_repo_token: Option<String>,
    /// For in_repo mode: source ID reference
    pub metadata_repo_source_id: Option<String>,
    /// Path prefix within repo (default: '.fold/')
    pub metadata_repo_path_prefix: Option<String>,

    // Webhook loop prevention
    /// JSON array of author patterns to ignore during webhook processing
    pub ignored_commit_authors: Option<String>,

    // Decay algorithm configuration
    /// Weight for retrieval strength vs semantic similarity (0.0-1.0), default 0.3
    pub decay_strength_weight: Option<f64>,
    /// Half-life in days for memory decay, default 30.0
    pub decay_half_life_days: Option<f64>,

    // Git integration
    /// Whether to auto-commit fold/ changes after indexing (default: true)
    pub auto_commit_enabled: Option<bool>,

    // Indexing limits
    /// Largest file to index, in bytes. None uses the server default.
    /// Resolve it with `fold_core::config::effective_max_file_bytes`
    /// rather than reading it directly.
    pub max_file_bytes: Option<i64>,

    // Timestamps
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Project {
    /// Create a new project with generated ID and slug
    pub fn new(name: String) -> Self {
        let now = Utc::now();
        Self {
            id: new_id(),
            slug: slugify(&name),
            name,
            description: None,
            root_path: None, // Derived from repository local_path
            index_patterns: Some(serde_json::to_string(&default_index_patterns()).unwrap()),
            ignore_patterns: Some(serde_json::to_string(&default_ignore_patterns()).unwrap()),
            team_members: None,
            owner: None,
            metadata: None,
            metadata_repo_enabled: false,
            metadata_repo_mode: Some("in_repo".to_string()),
            metadata_repo_provider: None,
            metadata_repo_owner: None,
            metadata_repo_name: None,
            metadata_repo_branch: None,
            metadata_repo_token: None,
            metadata_repo_source_id: None,
            metadata_repo_path_prefix: Some(".fold/".to_string()),
            ignored_commit_authors: None,
            decay_strength_weight: None, // Use default 0.3
            decay_half_life_days: None,  // Use default 30.0
            auto_commit_enabled: None,   // Use default true
            max_file_bytes: None,        // Use the server default
            created_at: now,
            updated_at: now,
        }
    }

    /// Create from ProjectCreate request
    pub fn from_create(data: ProjectCreate, owner: Option<String>) -> Self {
        let now = Utc::now();
        // Only internal storage is supported
        let mode = "in_repo";
        Self {
            id: new_id(),
            slug: slugify(&data.name),
            name: data.name,
            description: data.description,
            root_path: None, // Derived from repository local_path
            index_patterns: Some(serde_json::to_string(&data.index_patterns).unwrap()),
            ignore_patterns: Some(serde_json::to_string(&data.ignore_patterns).unwrap()),
            team_members: if data.team_members.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&data.team_members).unwrap())
            },
            owner,
            metadata: if data.metadata.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&data.metadata).unwrap())
            },
            // Metadata storage is always enabled (internal mode)
            metadata_repo_enabled: true,
            metadata_repo_mode: Some(mode.to_string()),
            metadata_repo_provider: data.meta_source_config.as_ref().and_then(|c| {
                c.get("provider")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
            }),
            metadata_repo_owner: data.meta_source_config.as_ref().and_then(|c| {
                c.get("owner")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
            }),
            metadata_repo_name: data.meta_source_config.as_ref().and_then(|c| {
                c.get("repo")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
            }),
            metadata_repo_branch: data.meta_source_config.as_ref().and_then(|c| {
                c.get("branch")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
            }),
            metadata_repo_token: None, // Set separately for security
            metadata_repo_source_id: data.meta_source_id,
            metadata_repo_path_prefix: data.meta_path.or_else(|| Some(".fold/".to_string())),
            ignored_commit_authors: None,
            decay_strength_weight: None,
            decay_half_life_days: None,
            auto_commit_enabled: None, // Default true
            max_file_bytes: None,      // Use the server default
            created_at: now,
            updated_at: now,
        }
    }

    /// Parse index patterns from JSON string.
    /// Returns the user-configured include patterns, defaulting to ["**/*"] (all files).
    pub fn index_patterns_vec(&self) -> Vec<String> {
        self.index_patterns
            .as_ref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(default_index_patterns)
    }

    /// Parse ignore patterns from JSON string.
    /// Returns only the user-configured exclude patterns (empty by default).
    pub fn ignore_patterns_vec(&self) -> Vec<String> {
        self.ignore_patterns
            .as_ref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_else(default_ignore_patterns)
    }

    /// Returns the full exclude list: safety ignores + user-configured ignores.
    /// This is what the indexer and count_indexable_files should use.
    pub fn effective_ignore_patterns(&self) -> Vec<String> {
        let mut patterns = safety_ignore_patterns();
        for p in self.ignore_patterns_vec() {
            if !patterns.contains(&p) {
                patterns.push(p);
            }
        }
        patterns
    }

    /// Parse team members from JSON string
    pub fn team_members_vec(&self) -> Vec<String> {
        self.team_members
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }

    /// Parse metadata from JSON string
    pub fn metadata_map(&self) -> HashMap<String, serde_json::Value> {
        self.metadata
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }

    /// Parse ignored commit authors from JSON string
    pub fn ignored_commit_authors_vec(&self) -> Vec<String> {
        self.ignored_commit_authors
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }

    /// Get the strength weight for decay blending, with default fallback.
    pub fn get_decay_strength_weight(&self) -> f64 {
        self.decay_strength_weight.unwrap_or(0.3)
    }

    /// Get the half-life in days for decay, with default fallback.
    pub fn get_decay_half_life_days(&self) -> f64 {
        self.decay_half_life_days.unwrap_or(30.0)
    }

    /// Get the collection name for this project in Qdrant
    pub fn collection_name(&self, prefix: &str) -> String {
        format!("{}{}", prefix, self.slug)
    }

    /// Get the typed meta storage type.
    /// Currently only Internal is supported.
    pub fn get_meta_storage_type(&self) -> MetaStorageType {
        // Only internal storage is supported for now
        MetaStorageType::Internal
    }

    /// Get meta source config as JSON (reconstructed from fields)
    pub fn meta_source_config_value(&self) -> Option<serde_json::Value> {
        self.metadata_repo_provider.as_ref()?;
        let mut config = serde_json::Map::new();
        if let Some(ref provider) = self.metadata_repo_provider {
            config.insert("provider".to_string(), serde_json::json!(provider));
        }
        if let Some(ref owner) = self.metadata_repo_owner {
            config.insert("owner".to_string(), serde_json::json!(owner));
        }
        if let Some(ref repo) = self.metadata_repo_name {
            config.insert("repo".to_string(), serde_json::json!(repo));
        }
        if let Some(ref branch) = self.metadata_repo_branch {
            config.insert("branch".to_string(), serde_json::json!(branch));
        }
        Some(serde_json::Value::Object(config))
    }

    /// Check if using internal meta storage (in_repo mode)
    pub fn uses_internal_meta(&self) -> bool {
        self.metadata_repo_mode.as_deref() != Some("separate")
    }

    /// Get the meta storage base path
    pub fn meta_base_path(&self) -> String {
        self.metadata_repo_path_prefix
            .clone()
            .unwrap_or_else(|| ".fold/".to_string())
    }

    /// Check if metadata repo sync is enabled
    pub fn is_meta_enabled(&self) -> bool {
        self.metadata_repo_enabled
    }

    /// Get the metadata repo provider type
    pub fn meta_provider(&self) -> Option<&str> {
        self.metadata_repo_provider.as_deref()
    }

    /// Check if auto-commit is enabled for fold/ changes.
    /// Default is true if not explicitly set.
    pub fn auto_commit_enabled(&self) -> bool {
        self.auto_commit_enabled.unwrap_or(true)
    }
}

/// Convert text to a URL-safe slug
pub fn slugify(text: &str) -> String {
    text.to_lowercase()
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c
            } else if c.is_whitespace() || c == '-' || c == '_' {
                '-'
            } else {
                '\0'
            }
        })
        .filter(|c| *c != '\0')
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slugify() {
        assert_eq!(slugify("Hello World"), "hello-world");
        assert_eq!(slugify("  My Project  "), "my-project");
        assert_eq!(slugify("Test--Project"), "test-project");
        assert_eq!(slugify("Special!@#$%Characters"), "specialcharacters");
        assert_eq!(slugify("Already-Slugified"), "already-slugified");
    }

    #[test]
    fn test_project_collection_name() {
        let project = Project::new("My Test Project".to_string());
        assert_eq!(project.collection_name("fold_"), "fold_my-test-project");
    }

    #[test]
    fn test_effective_ignores_include_sensitive_key_material() {
        let project = Project::new("Test Project".to_string());
        let patterns = project.effective_ignore_patterns();

        for expected in [
            "**/*.key",
            "**/*.pem",
            "**/*.crt",
            "**/*.cer",
            "**/*.der",
            "**/*.csr",
            "**/*.p7b",
            "**/*.p7c",
            "**/*.p8",
            "**/*.p12",
            "**/*.pfx",
            "**/*.ppk",
            "**/*.pvk",
            "**/*.snk",
            "**/*.jks",
            "**/*.keystore",
            "**/*.kdb",
            "**/*.kdbx",
            "**/*.gpg",
            "**/*.pgp",
            "**/*private*.asc",
            "**/id_rsa",
            "**/id_dsa",
            "**/id_ecdsa",
            "**/id_ed25519",
        ] {
            assert!(
                patterns.iter().any(|pattern| pattern == expected),
                "missing safety ignore pattern: {expected}"
            );
        }
    }

    /// Credential dotfiles are safety ignores (#52): non-overridable,
    /// regardless of the project's include/exclude patterns.
    #[test]
    fn test_safety_ignores_include_credential_dotfiles() {
        let project = Project::new("Test Project".to_string());
        let patterns = project.effective_ignore_patterns();

        // `**/.env*` covers every `.env.<name>` variant (.env.local,
        // .env.production, .env.staging.local, .envrc); the matcher in
        // fold-core excepts templates (is_env_template).
        for expected in [
            "**/.env",
            "**/.env*",
            "**/*.env",
            "**/.npmrc",
            "**/.netrc",
            "**/.pgpass",
            "**/.git-credentials",
            "**/.pypirc",
            "**/.dockercfg",
            "**/.htpasswd",
        ] {
            assert!(
                patterns.iter().any(|pattern| pattern == expected),
                "missing credential dotfile safety ignore: {expected}"
            );
        }

        // .env.example and .env.sample stay indexable: no safety pattern
        // may name them.
        assert!(
            !patterns
                .iter()
                .any(|p| p.contains(".env.example") || p.contains(".env.sample")),
            "safety ignores must not target .env.example or .env.sample"
        );
    }
}
