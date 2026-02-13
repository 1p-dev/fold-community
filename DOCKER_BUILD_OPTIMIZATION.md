# Docker Build Optimization

This document explains the Docker build optimizations implemented for Fold.

## Overview

Two Dockerfile variants are available:

1. **`Dockerfile`** - cargo-chef caching (good for local development)
2. **`Dockerfile.buildkit`** - BuildKit cache mounts (fastest, used in CI)

**Note**: `Dockerfile` has been updated from the original to use cargo-chef. The original is saved as `Dockerfile.original` for reference.

## Performance Comparison

### Before Optimization
- **First build**: ~8-15 minutes (depends on hardware)
- **Rebuild after code change**: ~8-15 minutes (rebuilds everything!)
- **Rebuild after dependency change**: ~8-15 minutes

### After Optimization (cargo-chef)
- **First build**: ~10-17 minutes (slightly slower due to chef overhead)
- **Rebuild after code change**: ~2-4 minutes (only rebuilds application)
- **Rebuild after dependency change**: ~8-15 minutes (rebuilds deps layer)

### After Optimization (BuildKit cache mounts)
- **First build**: ~10-17 minutes
- **Rebuild after code change**: ~1-3 minutes (even faster!)
- **Rebuild after dependency change**: ~4-7 minutes (cached registry!)

## How It Works

### 1. `.dockerignore`
Prevents copying unnecessary files into the Docker build context:
- Build artifacts (`target/`)
- Data files (`data/`, `*.db`)
- Git history (`.git/`)
- Scripts and documentation

**Impact**: Faster `COPY` operations, smaller build context

### 2. cargo-chef (Dockerfile.optimized)
Splits the build into layers:
1. **Planner stage**: Analyzes dependencies
2. **Cook stage**: Builds dependencies (cached!)
3. **Build stage**: Builds application (only this rebuilds on code changes)

**Key insight**: Dependencies rarely change, so caching them in a separate layer saves ~80% of rebuild time.

### 3. BuildKit Cache Mounts (Dockerfile.buildkit)
Goes beyond layer caching by persisting:
- Cargo registry (crates.io index and downloads)
- Cargo git dependencies
- Build artifacts in `target/`

**Key insight**: Even when dependencies change, we don't re-download them from crates.io.

## Usage

### Local Development

```powershell
# Build with cargo-chef caching
.\version.ps1 0.2.0 -Build
```

For even faster local builds, you can manually use the BuildKit version:
```powershell
docker buildx build -f Dockerfile.buildkit -t fold:latest .
```

### GitHub Actions

The CI workflow (`.github/workflows/ci.yml`) automatically:
- Uses `Dockerfile.buildkit` for **fastest** builds
- Enables GitHub Actions cache (`cache-from: type=gha`)
- Uses BuildKit cache mounts for cargo registry and build artifacts
- Caches Rust dependencies for test jobs
- Builds on every push to `main`
- Builds and **publishes** on version tags (`v*.*.*`)

**Expected CI performance**:
- First build: ~10-15 minutes
- Subsequent builds (code changes): ~1-3 minutes
- Subsequent builds (dependency changes): ~4-7 minutes

### Manual Docker Build

```bash
# Optimized build
docker buildx build -f Dockerfile.optimized -t fold:latest .

# BuildKit build
docker buildx build -f Dockerfile.buildkit -t fold:latest .
```

## GitHub Actions Cache Strategy

The CI workflow uses two caching strategies:

### 1. Rust Test Cache
Caches cargo registry, git, and build artifacts for the test job:
- `~/.cargo/registry/` - Downloaded crates
- `~/.cargo/git/` - Git dependencies
- `target/` - Build artifacts

### 2. Docker Build Cache
Uses GitHub Actions cache backend (`type=gha`):
- Caches all Docker layers
- Shared across workflow runs
- Automatic cleanup of old cache entries

## Which Dockerfile Should You Use?

### Local Development
- **`Dockerfile.optimized`** - Best balance of speed and compatibility
- **`Dockerfile.buildkit`** - Use if you want maximum speed and have BuildKit enabled

### CI/CD
- **`Dockerfile.optimized`** - Works everywhere, good caching
- **`Dockerfile.buildkit`** - Can be used with GHA but `type=gha` cache already optimizes this

### Production Builds
- **`Dockerfile.optimized`** - Recommended for consistency

## Verifying Cache is Working

### cargo-chef
Look for these log messages:
```
[Stage 2] Building dependencies - this layer is cached!
```

On subsequent builds, this stage should complete in seconds if cached.

### BuildKit Cache Mounts
Look for these log messages:
```
CACHED [builder 4/5] RUN --mount=type=cache...
```

The `CACHED` prefix indicates the layer was reused.

### GitHub Actions
Check the workflow run logs for:
```
Cache restored from key: gha-...
```

## Tips for Maximum Performance

1. **Don't change `Cargo.toml` unnecessarily** - Version bumps trigger dependency rebuilds
2. **Use `.dockerignore`** - Keep the build context small
3. **Enable BuildKit** - Set `DOCKER_BUILDKIT=1` or use `docker buildx`
4. **Prune old caches** - Run `docker buildx prune` periodically

## Troubleshooting

### "cargo-chef not found"
The optimized Dockerfiles install cargo-chef automatically. If building fails, ensure you're using the correct Dockerfile.

### Cache not working
1. Ensure BuildKit is enabled: `docker buildx ls`
2. Check cache size: `docker buildx du`
3. Clear cache and rebuild: `docker buildx prune && docker buildx build ...`

### CI builds still slow
1. Check if cache was restored (see workflow logs)
2. Verify `cache-to: mode=max` is set (exports all layers)
3. Check cache storage limits (GitHub Actions has 10GB limit)

## Further Reading

- [cargo-chef documentation](https://github.com/LukeMathWalker/cargo-chef)
- [Docker BuildKit documentation](https://docs.docker.com/build/buildkit/)
- [GitHub Actions cache documentation](https://docs.github.com/en/actions/using-workflows/caching-dependencies-to-speed-up-workflows)
