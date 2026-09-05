# Dendrophylax Roadmap

Clean-room Rust rewrite of `microflower`, using Turso for durable local-first state.

```text
Microgarden
    │
    ▼
Unix socket API
    │
    ▼
Dendrophylax
    │
    ├── jobs/state ───── Turso
    ├── runtime ──────── Docker / Compose
    ├── routing ──────── Caddy
    ├── releases ─────── filesystem
    └── secrets ──────── host-owned
```

## Phase 0 — Project Foundation

- [x] Create `dendrophylax` Rust crate
- [x] Establish `lib.rs` + binary layout
- [x] Add Tokio / Axum / Serde / Turso / tracing
- [x] Establish TDD workflow
- [x] Rename persistence package to `store`

## Phase 1 — Core Daemon Skeleton

- [x] `Store`
- [x] Local Turso DB
- [x] In-memory DB for tests
- [x] Migrations on startup
- [x] `/v1/status`
- [x] Unix socket server
- [x] Database health check

## Phase 2 — Durable Job System

> Current phase

- [x] `Job`
- [x] `NewJob`
- [x] `JobKind`
- [x] `JobStatus`
- [x] `jobs` table
- [x] `job_events` table
- [x] `create_job()`
- [x] `find_job()`
- [x] `claim_next_job()`
- [x] Atomic claim transaction
- [x] Attempt tracking
- [x] `StorageError`
- [ ] `succeed_job()`
- [ ] `fail_job()`
- [ ] Legal state-transition tests
- [ ] Job event querying
- [ ] Stale/running-job recovery

```text
                 ┌───────────┐
                 │  queued   │
                 └─────┬─────┘
                       │ claim
                       ▼
                 ┌───────────┐
                 │  running  │
                 └─────┬─────┘
                       │
              ┌────────┴────────┐
              │                 │
              ▼                 ▼
        ┌───────────┐     ┌───────────┐
        │ succeeded │     │  failed   │
        └───────────┘     └───────────┘
```

## Phase 3 — Worker Runtime

- [ ] Worker abstraction
- [ ] Executor trait
- [ ] Polling loop
- [ ] Graceful shutdown
- [ ] Dispatch by `JobKind`
- [ ] Success propagation
- [ ] Failure propagation
- [ ] Panic/task isolation
- [ ] Recovery after daemon restart

## Phase 4 — API Contract

- [ ] `POST /v1/jobs`
- [ ] `GET /v1/jobs/:id`
- [ ] `GET /v1/jobs/:id/events`
- [ ] Request validation
- [ ] Structured API errors
- [ ] API versioning
- [ ] Socket permissions
- [ ] Microgarden client contract

## Phase 5 — Host Process Boundary

- [ ] Constrained process runner
- [ ] Command argument validation
- [ ] stdout/stderr capture
- [ ] Timeout handling
- [ ] Cancellation
- [ ] Prohibit arbitrary shell commands
- [ ] Process execution tests

```text
API request
    │
    ▼
domain operation
    │
    ▼
known command enum
    │
    ▼
process runner
```

Not:

```text
API request
    │
    ▼
arbitrary shell string
```

## Phase 6 — Container Runtime

- [ ] Runtime trait
- [ ] Docker availability probe
- [ ] Image pull
- [ ] `docker compose up`
- [ ] `docker compose down`
- [ ] Restart
- [ ] Inspect/status
- [ ] Logs
- [ ] Container naming rules
- [ ] Persistent volume handling
- [ ] Resource limits

## Phase 7 — Release Model

- [ ] `Release`
- [ ] `Deployment`
- [ ] Release repository
- [ ] Staging directory
- [ ] SHA-256 verification
- [ ] Safe archive extraction
- [ ] Immutable releases
- [ ] Current-release pointer
- [ ] Previous-release retention
- [ ] Cleanup policy

```text
upload
  ↓
staging
  ↓
verify
  ↓
extract
  ↓
candidate release
  ↓
deploy
```

## Phase 8 — Container Deployment Pipeline

- [ ] Deployment job payload
- [ ] Prepare release
- [ ] Pull image
- [ ] Render Compose config
- [ ] Start candidate
- [ ] Record deployment state
- [ ] Teardown failed candidate

## Phase 9 — Health and Promotion

- [ ] Health-check model
- [ ] HTTP probes
- [ ] TCP probes if needed
- [ ] Retry/backoff
- [ ] Startup grace period
- [ ] Candidate promotion
- [ ] Rollback to previous healthy release
- [ ] Deployment events

```text
candidate
    │
    ▼
 health
 ┌──┴───┐
 │      │
pass   fail
 │      │
 ▼      ▼
promote rollback
```

## Phase 10 — Static Deployments

- [ ] Static release type
- [ ] Artifact extraction
- [ ] Static root management
- [ ] Atomic release switch
- [ ] Unavailable/fallback page
- [ ] Cleanup

## Phase 11 — Caddy Integration

- [ ] Caddy admin client
- [ ] Route creation
- [ ] Route update
- [ ] Route removal
- [ ] Static targets
- [ ] Container targets
- [ ] Wildcard/subdomain handling
- [ ] Rollback-safe configuration changes

## Phase 12 — Registry + Secrets

- [ ] Image-reference validation
- [ ] GHCR/public registry support
- [ ] Private registry credentials
- [ ] Environment variables
- [ ] Encrypted secrets
- [ ] Host-owned secret storage
- [ ] Prevent secrets from entering logs
- [ ] Controlled injection into containers

## Phase 13 — Turso Local-First Synchronization

- [ ] Local DB remains authoritative for host execution
- [ ] Configure Turso Cloud replica
- [ ] Explicit `push()`
- [ ] Explicit `pull()`
- [ ] Sync policy
- [ ] Offline behavior
- [ ] Conflict policy
- [ ] Sync status/diagnostics

Design invariant:

```text
Internet down
     │
     ▼
Dendrophylax still works
     │
     ├── jobs
     ├── deployments
     ├── rollback
     └── local administration
```

Turso Cloud should add durability and visibility, not become a prerequisite for controlling the host.

## Phase 14 — Observability and Maintenance

- [ ] Structured tracing
- [ ] Job history
- [ ] Deployment history
- [ ] Runtime logs
- [ ] Diagnostics endpoint
- [ ] Disk usage
- [ ] Cleanup jobs
- [ ] Orphan detection
- [ ] Database integrity checks

## Phase 15 — Security Hardening

- [ ] Unix socket ownership/mode
- [ ] Path traversal protection
- [ ] Canonical path checks
- [ ] Archive bomb limits
- [ ] Argument validation
- [ ] Environment sanitization
- [ ] Privilege review
- [ ] systemd hardening
- [ ] Filesystem permission audit

## Phase 16 — systemd / Pi Deployment

- [ ] `dendrophylax.service`
- [ ] `/run/dendrophylax/`
- [ ] Persistent state directory
- [ ] Startup recovery
- [ ] Shutdown handling
- [ ] Restart policy
- [ ] Log integration
- [ ] Pi install/bootstrap script

## Phase 17 — Microgarden Integration

- [ ] Rust API contract finalized
- [ ] Microgarden Dendrophylax client
- [ ] Deploy via Dendrophylax
- [ ] Restart/remove via Dendrophylax
- [ ] Job status UI
- [ ] Deployment events UI
- [ ] Logs
- [ ] Remove Microflower-specific code

## Phase 18 — Cutover

- [ ] Run Microflower and Dendrophylax side-by-side in testing
- [ ] Deploy Flowerpress through Dendrophylax
- [ ] Test static deployment
- [ ] Test private image
- [ ] Test persistent volumes
- [ ] Simulate health failure
- [ ] Simulate network loss
- [ ] Simulate daemon restart mid-job
- [ ] Verify rollback
- [ ] Switch Microgarden permanently
- [ ] Retire Microflower

## Immediate Path

```text
NOW
 │
 ├─ succeed_job()
 ├─ fail_job()
 ├─ transition tests
 │
 ▼
worker
 │
 ▼
API job submission
 │
 ▼
process runner
 │
 ▼
Docker
```

## First Major Milestone

The first meaningful Dendrophylax milestone is reached when a fake deployment job can be submitted through the Unix socket, claimed by a worker, executed by a stub executor, and persisted with complete event history without involving Docker.
