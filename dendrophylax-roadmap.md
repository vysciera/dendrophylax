# Dendrophylax Roadmap

Rust rewrite of `microflower`, using Turso for durable local-first state.
Dendrophylax is the source of truth for the host; Cypress is an interface to it.

```text
Cypress
    │
    ▼
Unix socket API
    │
    ▼
Dendrophylax
    │
    ├── state/jobs ───── Turso
    ├── runtime ──────── Docker Engine API (no compose)
    ├── builds ───────── docker build (process runner)
    ├── routing ──────── Caddy admin API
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
- [x] Configuration from the environment, absolute paths

## Phase 2 — Durable Job System

- [x] `Job`, `NewJob`, `JobKind`, `JobStatus`
- [x] Payload typed for its kind (`JobPayload`)
- [x] `jobs` and `job_events` tables, `CHECK` on kind and status
- [x] `create_job()` / `find_job()` / `claim_next_job()`
- [x] Atomic claim transaction, explicit rollback
- [x] Attempt tracking
- [x] `succeed_job()` / `fail_job()` / cancel
- [x] Legal state-transition tests
- [x] Job event querying
- [x] Stale/running-job recovery
- [x] Strict FIFO (UUID v7 ids)
- [x] Pruning of old jobs and events

## Phase 3 — Worker Runtime

- [x] Worker abstraction, `Executor` trait
- [x] Polling loop, wake on enqueue
- [x] Graceful shutdown
- [x] Dispatch by `JobKind`
- [x] Success and failure propagation, results
- [x] Panic/task isolation
- [x] Recovery after daemon restart
- [x] Worker pool with a heavy-job cap

## Phase 4 — API Contract

- [x] Application spec endpoints (`PUT /v1/applications/:id` → revision + `Reconcile`)
- [x] Release upload
- [x] `GET /v1/jobs/:id`, `/v1/jobs/:id/events`, cancel
- [x] Command endpoints (restart, snapshot, restore, reset, cleanup, rollback)
- [x] Request validation
- [x] Structured API errors
- [x] API versioning (`/v1`)
- [x] Socket permissions (0660, configurable group)
- [ ] Cypress client contract

## Phase 5 — Process Runner

- [x] Known-command enum (`Build`)
- [x] stdout/stderr capture
- [x] Timeout handling
- [x] Cancellation
- [x] No arbitrary shell commands
- [x] Process execution tests

## Phase 6 — Container Runtime

- [x] Docker trait with a fake
- [x] Engine API client over the socket (hyper, API pinned)
- [x] Image pull with progress
- [x] Create/start/stop/rename/remove, restart
- [x] Inspect/status, stats
- [x] Logs (demultiplexed)
- [x] `/events` stream
- [x] Container naming rules
- [x] Persistent volume handling
- [x] Resource limits

## Phase 7 — Release Model

- [x] `Release` (static, image, source)
- [x] Release repository
- [x] Staging directory
- [x] SHA-256 verification
- [x] Safe archive extraction
- [x] Immutable releases
- [x] Current-release pointer (the current spec revision)
- [x] Retention: kept while a retained revision refers to it

## Phase 8 — Container Deployment Pipeline

- [x] Reconcile job for one application
- [x] Prepare release
- [x] Pull image / build source
- [x] Start candidate
- [x] Record deployment state
- [x] Teardown failed candidate

## Phase 9 — Health and Promotion

- [x] HTTP probes (probe container on the app network)
- [x] Retry until timeout
- [x] Candidate promotion by rename
- [x] Keep the previous runtime on failure
- [x] Rollback to an earlier revision, with its data
- [x] Deployment records

## Phase 10 — Static Deployments

- [x] Static release type
- [x] Artifact extraction
- [x] Static server (`dendrophylax serve-static`)
- [x] Atomic release switch
- [x] Unavailable page (503 route)

## Phase 11 — Caddy Integration

- [x] Caddy admin client
- [x] Managed routes rendered from stored specs
- [x] Container and static targets
- [x] Private and unavailable routes
- [x] Only reload on change

## Phase 12 — Registry + Secrets

- [x] Image-reference validation
- [x] GHCR/public registry support
- [x] Private registry credentials (GHCR)
- [x] Environment variables
- [x] Host-owned secret storage
- [x] Secrets kept out of logs and API responses
- [x] Read-only secret files in containers
- [ ] Encrypted secrets at rest

## Phase 13 — Turso Local-First Synchronization

- [x] Local DB remains authoritative for host execution
- [ ] Configure Turso Cloud replica
- [ ] Explicit `push()` / `pull()`
- [ ] Sync policy, offline behavior, conflict policy
- [ ] Sync status/diagnostics

Design invariant: Turso Cloud adds durability and visibility, never becomes a
prerequisite for controlling the host.

## Phase 14 — Snapshots and Storage

- [x] tar.gz snapshots keeping modes and ownership
- [x] Pre-deploy, pre-rollback, pre-reset and pre-remove snapshots
- [x] Restore and data reset commands
- [x] Retention
- [x] Storage view

## Phase 15 — Source Builds

- [x] Source ZIP releases
- [x] Build through the process runner, output in job events
- [x] Isolated Docker client state per build

## Phase 16 — Observability and Maintenance

- [x] Structured tracing
- [x] Job history and deployment records
- [x] Runtime logs
- [x] Disk usage
- [x] Periodic cleanup jobs
- [x] Orphan detection
- [ ] Database integrity checks

## Phase 17 — Security Hardening

- [x] Unix socket ownership/mode
- [x] Path traversal protection, canonical path checks
- [x] Archive bomb limits
- [x] Argument validation
- [x] Locked-down containers
- [x] systemd hardening
- [ ] Caller identity on the socket (`SO_PEERCRED`)

## Phase 18 — systemd / Pi Deployment

- [x] `dendrophylax.service`
- [x] `/run/dendrophylax/`
- [x] Persistent state directory
- [x] Startup recovery and boot reconcile
- [x] Shutdown handling
- [x] Pi bootstrap script

## Phase 19 — Cypress Becomes a Thin Client

- [ ] Cypress Dendrophylax client
- [ ] Deploy, restart, remove via Dendrophylax
- [ ] Job status and deployment events UI
- [ ] Logs
- [ ] Remove Cypress's application state

## Phase 20 — Cutover

- [ ] Import specs from Microgarden's database
- [ ] Run Microflower and Dendrophylax side by side in testing
- [ ] Deploy Flowerpress through Dendrophylax
- [ ] Test static deployment, private image, persistent volumes
- [ ] Simulate health failure, network loss, daemon restart mid-job
- [ ] Verify rollback
- [ ] Retire Microflower
