# Deployment & Operations Guide

A comprehensive guide for deploying and operating Fold in production.

---

## Production Architecture Overview

```
                    ┌──────────────────┐
                    │   DNS / CDN      │
                    │  (CloudFlare)    │
                    └────────┬─────────┘
                             │
              ┌──────────────┼──────────────┐
              │              │              │
         ┌────▼────┐    ┌────▼────┐   ┌───▼────┐
         │  Fold   │    │  Fold   │   │ Fold   │
         │ Server  │    │ Server  │   │Server  │
         │   #1    │    │   #2    │   │  #N    │
         └────┬────┘    └────┬────┘   └───┬────┘
              │              │             │
         ┌────┴──────────────┴─────────────┘
         │
    ┌────▼────────────────────────────┐
    │   Shared Storage Layer           │
    │                                  │
    │  ┌──────────────────────────┐   │
    │  │  SQLite Database         │   │
    │  │  (data/fold.db)          │   │
    │  └──────────────────────────┘   │
    │                                  │
    │  ┌──────────────────────────┐   │
    │  │  fold/ Directory         │   │
    │  │  (git-native memories)   │   │
    │  └──────────────────────────┘   │
    └────┬────────────────────────────┘
         │
    ┌────┴──────────┬──────────────┐
    │               │              │
┌───▼───┐       ┌──▼───┐      ┌───▼──┐
│Qdrant │       │Redis │      │S3/NAS│
│Vector │       │Cache │      │Backups
│Store  │       │(opt) │      │      │
└───────┘       └──────┘      └──────┘
```

**Key components:**
- **Fold Servers** - Stateless Axum application (scale horizontally)
- **SQLite Database** - Metadata and relationships (on shared volume)
- **fold/ Directory** - Git-native memory storage (on shared volume)
- **Qdrant** - Vector database (replicated for HA)
- **Redis (optional)** - Session cache and rate limiting

---

## Docker Deployment

Pre-built images are available from GitHub Container Registry:

```bash
docker pull ghcr.io/1p-dev/fold-community:latest
docker pull ghcr.io/1p-dev/fold-community-ui:latest
```

### Quick Start with Docker Compose

```yaml
version: '3.8'

services:
  fold:
    image: ghcr.io/1p-dev/fold-community:latest
    ports:
      - "8765:8765"
    environment:
      DATABASE_PATH: /data/fold.db
      QDRANT_URL: http://qdrant:6333
      PUBLIC_URL: https://fold.example.com
      GOOGLE_API_KEY: ${GOOGLE_API_KEY}
      RUST_LOG: fold=info
    volumes:
      - fold-data:/data
      - fold-repository:/fold
    depends_on:
      - qdrant
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost:8765/health"]
      interval: 10s
      timeout: 5s
      retries: 3

  qdrant:
    image: qdrant/qdrant:latest
    ports:
      - "6333:6333"
    volumes:
      - qdrant-data:/qdrant/storage
    environment:
      QDRANT__TELEMETRY_DISABLED: "true"
      QDRANT_API_KEY: ${QDRANT_API_KEY}
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost:6333/health"]

volumes:
  fold-data:
    driver: local
  fold-repository:
    driver: local
  qdrant-data:
    driver: local
```

### Production Docker Compose

```yaml
version: '3.8'

services:
  fold:
    image: ghcr.io/1p-dev/fold-community:0.7.0  # Pin specific version
    replicas: 3                 # Scale horizontally
    environment:
      DATABASE_PATH: /shared/fold.db
      QDRANT_URL: http://qdrant-primary:6333
      RUST_LOG: fold=info
      DECAY_HALF_LIFE_DAYS: 30
      DECAY_STRENGTH_WEIGHT: 0.3
    volumes:
      - shared-storage:/shared  # Shared NFS or volume
    deploy:
      resources:
        limits:
          cpus: '2'
          memory: 2G
        reservations:
          cpus: '1'
          memory: 1G

  qdrant:
    image: qdrant/qdrant:latest
    environment:
      QDRANT__TELEMETRY_DISABLED: "true"
      QDRANT_API_KEY: ${QDRANT_API_KEY}
      # Cluster mode
      QDRANT_CLUSTER_ENABLED: 'true'
      QDRANT_CLUSTER_CONSENSUS_TICK_PERIOD_MS: 100
    volumes:
      - qdrant-data:/qdrant/storage

volumes:
  shared-storage:
    driver: local
    driver_opts:
      type: nfs
      o: addr=nfs-server,vers=4,soft,timeo=180,bg,tcp
      device: ":/exports/fold"
  qdrant-data:
    driver: local
```

---

## Database Setup

### SQLite Configuration

SQLite works well for Fold's workload (read-heavy, occasional writes):

```bash
# Database location (shared volume for multi-instance)
DATABASE_PATH=/shared/fold.db

# File permissions (production)
chmod 644 /shared/fold.db
```

**For multi-instance deployments:**
- Use network storage (NFS, EBS) for shared access
- SQLite handles read concurrency well
- Writes are serialised internally

### Backup Strategy

```bash
# Daily backup
0 2 * * * sqlite3 /shared/fold.db ".dump" | \
  gzip > /backups/fold-$(date +\%Y\%m\%d).sql.gz

# Test restore weekly
# Keep 30-day backup retention
find /backups -name "fold-*.sql.gz" -mtime +30 -delete
```

### Reclaiming Disk Space

Fold deletes old job history by itself (see [Job History Retention](./Configuration.md#job-history-retention)). SQLite reuses the freed space but keeps the file at its size. To shrink the file, for example after the first clean-up of a long-running server, stop Fold and run the command below. It needs free disk space of about the size of the database.

```bash
sqlite3 /shared/fold.db "VACUUM;"
```

### Database Recovery

If database becomes corrupted:

```bash
# Fold can rebuild from fold/ directory
1. Restore from backup OR delete corrupted file
2. Restart Fold
3. Database will be rebuilt from fold/ files
```

---

## Qdrant Configuration

### Single Instance (Development)

```bash
docker run -p 6333:6333 -e QDRANT__TELEMETRY_DISABLED=true qdrant/qdrant
```

### Replicated Cluster (Production)

```yaml
qdrant:
  image: qdrant/qdrant:latest
  environment:
    QDRANT__TELEMETRY_DISABLED: "true"
    QDRANT_CLUSTER_ENABLED: 'true'
    QDRANT_CLUSTER_CONSENSUS_TICK_PERIOD_MS: 100
  volumes:
    - qdrant-data:/qdrant/storage
  ports:
    - "6333:6333"  # REST API
    - "6334:6334"  # gRPC
```

### Performance Tuning

```yaml
qdrant:
  environment:
    # Indexing quality (higher = better, slower)
    QDRANT_HNSW_EF_CONSTRUCT: 400
    QDRANT_HNSW_M: 16

    # Search quality
    QDRANT_HNSW_EF_SEARCH: 100

    # Memory usage
    QDRANT_HNSW_MAX_INDEXING_THREADS: 4
```

### Monitoring

```bash
# Collection statistics
curl http://localhost:6333/collections/fold_memories

# Performance metrics
curl http://localhost:6333/collections/fold_memories/points/count

# Cluster status
curl http://localhost:6333/cluster
```

---

## SSL/TLS with Nginx

### Basic Nginx Reverse Proxy

```nginx
upstream fold {
    server fold1:8765;
    server fold2:8765;
    server fold3:8765;
}

server {
    listen 443 ssl http2;
    server_name fold.example.com;

    ssl_certificate /etc/letsencrypt/live/fold.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/fold.example.com/privkey.pem;

    # Security headers
    add_header Strict-Transport-Security "max-age=31536000" always;
    add_header X-Content-Type-Options "nosniff" always;
    add_header X-Frame-Options "DENY" always;

    location / {
        proxy_pass http://fold;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # Websocket support (for SSE)
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";

        proxy_connect_timeout 60s;
        proxy_send_timeout 60s;
        proxy_read_timeout 60s;
    }
}

# Redirect HTTP to HTTPS
server {
    listen 80;
    server_name fold.example.com;
    return 301 https://$server_name$request_uri;
}
```

### With Let's Encrypt (Certbot)

```bash
# Install certificate
certbot certonly --standalone -d fold.example.com

# Auto-renew
certbot renew --quiet  # in crontab
```

---

## Monitoring and Observability

### Health Checks

```bash
# Basic health
curl http://localhost:8765/health

# Detailed status
curl http://localhost:8765/status/jobs
```

### Logging

```bash
# View logs
docker-compose logs -f fold

# Persistent logs
docker-compose logs fold > /var/log/fold.log 2>&1 &
```

### Metrics

Export Prometheus metrics:

```bash
curl http://localhost:8765/metrics
```

Configure Prometheus scrape:

```yaml
scrape_configs:
  - job_name: fold
    static_configs:
      - targets: ['localhost:8765']
```

---

## Scaling Strategies

### Horizontal Scaling

Deploy multiple Fold instances:

```bash
# Deploy 3 instances
docker-compose -f docker-compose.prod.yml up -d --scale fold=3

# Load balance across them
# (Nginx config above)
```

All instances:
- Share the same SQLite database (via NFS)
- Share the same fold/ directory
- Query the same Qdrant instance

### Performance Scaling

For high-traffic deployments:

1. **Add Redis cache** for session data
2. **Replicate Qdrant** for read scaling
3. **Optimise Nginx** with caching and compression

---

## Backup and Disaster Recovery

### Backup Components

```bash
# 1. Database
sqlite3 /shared/fold.db ".dump" | gzip > fold.sql.gz

# 2. Memories (fold/ directory)
tar czf fold-repository.tar.gz /shared/fold/

# 3. Configuration
tar czf fold-config.tar.gz /etc/fold/
```

### Recovery Procedure

```bash
# 1. Restore database
gunzip < fold.sql.gz | sqlite3 /shared/fold.db

# 2. Restore fold/ directory
tar xzf fold-repository.tar.gz -C /shared/

# 3. Verify
curl http://localhost:8765/health
```

---

## Security Hardening

### Network Isolation

```yaml
# Docker network isolation
services:
  fold:
    networks:
      - fold-network

qdrant:
  networks:
    - fold-network

networks:
  fold-network:
    driver: bridge
```

### API Key Management

```bash
# Use secrets management (not .env files)
docker secret create google_api_key google-key.txt

# Reference in docker-compose
environment:
  GOOGLE_API_KEY_FILE: /run/secrets/google_api_key
```

### Rate Limiting

```bash
# Configure in Fold
RATE_LIMIT_REQUESTS=100
RATE_LIMIT_WINDOW=60

# Also configure at Nginx
limit_req_zone $binary_remote_addr zone=api:10m rate=10r/s;
location /api {
    limit_req zone=api burst=20;
}
```

---

## Production Readiness Checklist

- [ ] SSL/TLS certificates installed
- [ ] Database backups configured (daily)
- [ ] Health checks enabled
- [ ] Logging and monitoring active
- [ ] API rate limiting configured
- [ ] Database replication or backup tested
- [ ] Qdrant cluster replicated for HA
- [ ] Security headers configured (Nginx)
- [ ] API keys stored securely (not in git)
- [ ] Load balancer health checks configured
- [ ] Disaster recovery procedure documented
- [ ] Runbooks created for common operations

---

## Troubleshooting

### Fold won't start

```bash
# Check logs
docker-compose logs fold

# Verify database is accessible
sqlite3 /shared/fold.db ".tables"

# Check Qdrant connectivity
curl http://qdrant:6333/health
```

### High latency

```bash
# Check database size
ls -lh /shared/fold.db

# Monitor job queue
curl http://localhost:8765/status/jobs

# Check Qdrant performance
curl http://localhost:6333/collections/fold_memories
```

### Memory not indexed

```bash
# Check job status
curl http://localhost:8765/status/jobs

# Check project configuration
curl -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/api/projects/slug

# Trigger manual sync
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/api/projects/slug/sync
```
