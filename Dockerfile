# Use cargo-chef for dependency caching
# This splits the build into 3 stages:
# 1. Plan the build (extract dependency info)
# 2. Build dependencies (cached until Cargo.* changes)
# 3. Build the application (only rebuilds when source changes)

# Prebuilt cargo-chef binary: no install step, and immune to cargo-chef
# releases raising their MSRV past the pinned toolchain
FROM lukemathwalker/cargo-chef:latest-rust-1.88-bookworm AS chef
WORKDIR /app

# ============================================================================
# Stage 1: Analyze dependencies
# ============================================================================
FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

# ============================================================================
# Stage 2: Build dependencies (CACHED - only rebuilds when Cargo.* changes)
# ============================================================================
FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json

# Build dependencies - this layer is cached!
RUN cargo chef cook --release --recipe-path recipe.json -p fold-core

# ============================================================================
# Stage 3: Build application (only rebuilds when source code changes)
# ============================================================================
# Copy source and build (dependencies already compiled)
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY migrations ./migrations
RUN cargo build --release --bin fold-core

# ============================================================================
# Runtime stage (minimal final image)
# ============================================================================
FROM debian:bookworm-slim

LABEL org.opencontainers.image.source="https://github.com/1p-dev/fold-community" \
    org.opencontainers.image.url="https://1p.dev" \
    org.opencontainers.image.licenses="Apache-2.0" \
    org.opencontainers.image.title="Fold Community" \
    org.opencontainers.image.description="Fold Community semantic memory server"

RUN apt-get update && apt-get install -y \
    ca-certificates \
    curl \
    git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Copy binary
COPY --from=builder /app/target/release/fold-core /app/fold

# Create data directory
RUN mkdir -p /data

# Non-root user
RUN useradd -r -s /bin/false fold && \
    chown -R fold:fold /app /data

USER fold

EXPOSE 8765

# =============================================================================
# Environment Variables
# =============================================================================
# All configuration is done via environment variables. Pass them at runtime:
#   docker run -e GOOGLE_API_KEY=xxx -e QDRANT_URL=http://qdrant:6334 ...
#
# REQUIRED (at least one embedding provider):
#   GOOGLE_API_KEY        - Gemini API key for embeddings (recommended)
#   OPENAI_API_KEY        - OpenAI API key for embeddings
#   OLLAMA_URL            - Ollama base URL for local embeddings
#
# SERVER:
#   HOST                  - Bind address (default: 0.0.0.0)
#   PORT                  - Listen port (default: 8765)
#   PUBLIC_URL            - Public URL for OAuth callbacks (default: http://localhost:8765)
#   TLS_CERT_PATH         - Path to TLS certificate (optional)
#   TLS_KEY_PATH          - Path to TLS private key (optional)
#
# DATABASE:
#   DATABASE_PATH              - SQLite database path (default: /data/fold.db)
#   SQLITE_MAX_CONNECTIONS     - SQLite pool size (default: 5)
#   SQLITE_CACHE_SIZE_KB       - SQLite page cache per connection (default: 16000)
#   SQLITE_MMAP_SIZE_BYTES     - SQLite mmap allowance (default: 67108864)
#   QDRANT_URL                 - Qdrant vector DB URL (default: http://localhost:6334)
#   QDRANT_COLLECTION_PREFIX - Collection name prefix (default: fold_)
#
# AUTH (optional, for OAuth login):
#   ADMIN_BOOTSTRAP_TOKEN - Initial admin token for first-time setup
#   SESSION_SECRET        - Secret for session cookies (auto-generated if not set)
#   SESSION_MAX_AGE       - Session lifetime in seconds (default: 604800 / 7 days)
#
#   OAuth providers use pattern: AUTH_PROVIDER_{NAME}_{FIELD}
#   Example for GitHub:
#     AUTH_PROVIDER_GITHUB_TYPE=github
#     AUTH_PROVIDER_GITHUB_CLIENT_ID=xxx
#     AUTH_PROVIDER_GITHUB_CLIENT_SECRET=xxx
#     AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS=false  # default: false (set true for open sign-up)
#
# LLM (optional, for AI features):
#   ANTHROPIC_API_KEY     - Claude API key
#   ANTHROPIC_MODEL       - Model name (default: claude-3-5-haiku-20241022)
#   OPENROUTER_API_KEY    - OpenRouter API key
#   OPENROUTER_MODEL      - Model name (default: meta-llama/llama-3-8b-instruct:free)
#   OPENAI_API_KEY        - OpenAI API key (also used for embeddings)
#   OPENAI_MODEL          - Model name (default: gpt-4o-mini)
#
# EMBEDDINGS:
#   GEMINI_EMBEDDING_BASE_URL - Gemini API base URL (default: https://generativelanguage.googleapis.com/v1beta)
#   GEMINI_EMBEDDING_MODEL    - Gemini model (default: gemini-embedding-001)
#   OPENAI_EMBEDDING_MODEL  - OpenAI model (default: text-embedding-3-small)
#   OLLAMA_EMBEDDING_MODEL  - Ollama model (default: nomic-embed-text:latest)
#   EMBEDDING_DIMENSION     - Vector dimension (default: 768)
#
# STORAGE:
#   ATTACHMENTS_PATH      - Path for file attachments (default: /data/attachments)
#   SUMMARIES_PATH        - Path for summaries (default: /data/summaries)
#   MAX_ATTACHMENT_SIZE   - Max upload size in bytes (default: 10485760 / 10MB)
#   FOLD_PATH             - Base path for memory content (default: fold)
#
# INDEXING:
#   Cgroups limited to 512 MiB or less automatically use the low-memory profile.
#   INDEXING_CONCURRENCY         - Global parallel file limit (default: 4)
#   JOB_MAX_CONCURRENT_INDEXING  - Parallel project indexing limit (default: 2)
#   CHUNK_SUMMARY_CONCURRENCY    - Global summary-call limit (default: 6)
#   FILE_WATCHER_ENABLED         - Enable OS-level file watchers (default: true)
#
# LOGGING:
#   RUST_LOG              - Log level (default: fold=info,tower_http=info)
# =============================================================================

ENV HOST=0.0.0.0
ENV PORT=8765
ENV DATABASE_PATH=/data/fold.db
ENV ATTACHMENTS_PATH=/data/attachments
ENV SUMMARIES_PATH=/data/summaries
ENV RUST_LOG=fold=info,tower_http=info

HEALTHCHECK --interval=30s --timeout=10s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:8765/health || exit 1

CMD ["/app/fold"]
