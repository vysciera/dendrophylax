# dendrophylax

Dendrophylax runs applications on the Pi. It is the source of truth for the
host: it stores each application's spec and its revisions, releases, secrets,
snapshots and job history in its own Turso database and filesystem, and makes
Docker and Caddy match. Cypress is only an interface to it, over a Unix socket.

It replaces `microflower` (Go). The decisions behind the rewrite are in the
design record in the *new origami* project.

> *Dendrophylax lindenii*, the ghost orchid, is a leafless epiphyte: a network
> of photosynthetic roots on a tree trunk, in swampy forest in south-western
> Florida and Cuba.

## How it works

```text
Cypress ──(Unix socket, JSON)──▶ dendrophylax
                                   ├── state ──────── Turso (specs, revisions, releases, secrets, snapshots, jobs)
                                   ├── jobs ───────── durable queue, one active job per application
                                   ├── containers ─── Docker Engine API (hand-written client, API 1.44)
                                   ├── builds ─────── `docker build` (the only host command)
                                   ├── routing ────── Caddy admin API
                                   └── files ──────── releases, data, snapshots under the data root
```

- **One spec per application, applied as jobs.** `PUT /v1/applications/:id`
  stores a new revision and queues a `Reconcile` of that application only.
  Removal is explicit: `desired: absent`. Nothing is torn down for being left
  out of a list.
- **Deploys are gated.** A changed revision starts as a *candidate* container
  on the application's private network. Only when its health check passes is
  it renamed into place; otherwise the previous runtime keeps running. Container
  applications are stopped and snapshotted first, and their data is restored if
  the candidate fails.
- **Rollback** points the application at an earlier revision (its release and
  config) and restores the snapshot that holds that revision's data.
- **Offline restart.** On boot every stored application is reconciled from the
  database, with no network or Cypress needed.
- **Status is pushed** from Docker's `/events` stream.

### Jobs

`Reconcile`, `Restart`, `Snapshot`, `Restore`, `ResetData`, `Cleanup`, each
with a payload typed for its kind. Job ids are UUID v7, so the queue is strictly
FIFO. An application runs one job at a time and a host-wide job (cleanup) runs
alone; heavy jobs (deploys, restores, cleanup) share a cap. Commands are refused
with `409` while their application is busy; a reconcile always queues (joining
an already-queued one). Jobs record a stage, message, result and event history,
can be cancelled, and are marked failed if the daemon stopped while they ran.

## Application spec

```json
{
  "name": "Flowerpress",
  "release": "rel_3f1c0a9e2b7d4c6a8e5f1b2c",
  "desired": "running",
  "visibility": "public",
  "domains": [{ "hostname": "press.example.com", "primary": true }],
  "health": { "path": "/healthz", "timeout_seconds": 30 },
  "services": [
    {
      "name": "web",
      "routed": true,
      "persistent_path": "/data",
      "env": [{ "name": "MODE", "value": "production" }],
      "secrets": ["DATABASE_PASSWORD"],
      "limits": { "memory_mb": 1536, "cpu_percent": 200, "tmp_mb": 256, "stop_timeout_seconds": 45 },
      "snapshot_exclude": ["backups", "tmp"]
    }
  ]
}
```

- `desired`: `running`, `stopped` or `absent`.
- `visibility`: `public`, `unlisted`, or `private` (routed domains answer 404).
- `services` is a list with exactly one entry for now, the routed one, which
  runs the release and listens on port 8080.
- Container releases need a `persistent_path`; it is backed by
  `applications/<id>/data` on the host. Static releases take none.
- `secrets` are files at `/run/secrets/<name>` (lower case), with
  `<NAME>_FILE` set in the environment; `secret_env` injects them as plain
  environment variables instead (visible in `docker inspect`, so prefer files).
  Values never leave Dendrophylax, and are encrypted at rest (ChaCha20-Poly1305,
  key in `/etc/dendrophylax/secret.key`, kept off the data disk).
- `showcase` (default `false`) lets Cypress tell anyone the application's name,
  slug, address and whether it runs. It needs a `slug`, changing it doesn't
  redeploy, and a clone starts without it.
- `slug` (unique among live applications) and `description` are optional
  metadata for Cypress. `DENDROPHYLAX_*` names are reserved.
- Domains may not be, or sit under, the management hostname.
- `PUT` accepts `If-Match: "<revision>"` (`"0"` for a new application) and
  answers `412` if the spec changed since it was read.
- On an application's own network, Caddy also answers to the management
  hostname, so `https://<management hostname>` works from inside a container
  whatever the router does.
- Containers also get `DENDROPHYLAX_APP_ID`, `DENDROPHYLAX_REVISION`,
  `DENDROPHYLAX_RELEASE_ID`, `DENDROPHYLAX_RELEASE_VERSION` and
  `DENDROPHYLAX_PRIMARY_DOMAIN`.

- `limits` overrides the host defaults for one application:
  - `memory_mb` (64–65536);
  - `cpu_percent`, where 100 is one CPU (10–6400);
  - `tmp_mb`, the size of `/tmp` (1–16384). The `/tmp` tmpfs counts against
    the memory limit, so it must be smaller than `memory_mb`;
  - `stop_timeout_seconds`, how long the container has after SIGTERM before
    it is killed (1–600, default 15).
- `snapshot_exclude` lists paths inside the persistent data, relative to it,
  that snapshots leave out. Restores and rollbacks leave those paths as they
  are now. A data reset still empties everything. Use it for an application's
  own backups or scratch space. Changing it alone doesn't redeploy.

Every container runs with a read-only root, no capabilities and no new
privileges. Unless the spec's `limits` say otherwise, it gets a 64 MiB `/tmp`
and the host's memory and CPU limits; the PID limit always comes from the host.

A reconcile job may run for the build timeout (`DENDROPHYLAX_BUILD_TIMEOUT`,
default 45 minutes) plus an hour. Snapshot, restore and reset jobs may run for
an hour.

### Releases

| Kind | How it is created | What runs |
| --- | --- | --- |
| `image` | `POST …/releases/image` with `image` and optional `digest` (`sha256:…`) | the image, pinned to the digest if given |
| `static` | ZIP upload with `index.html` at its root (or in one top-level folder) | the static image serving the files read-only |
| `source` | ZIP upload with a `Dockerfile` at its root (or in one top-level folder) | an image built on the host |

Uploads stream into staging while being hashed, must match the SHA-256 given
with them, are extracted safely (no `..`, absolute paths or symlinks; size,
entry and CRC checks), and become immutable. A release is kept while any
retained revision refers to it (unreferenced uploads get a 24 h grace period).

## API

All endpoints are JSON over the socket. Errors are `{"error": "..."}`.

| Method | Path | |
| --- | --- | --- |
| GET | `/v1/status` | daemon, database, queue and Docker health |
| GET | `/v1/applications` | specs with last known status |
| GET, PUT | `/v1/applications/:id` | read, or store a new revision (202 + job) |
| GET | `/v1/applications/:id/revisions` | revision history |
| POST | `/v1/applications/:id/rollback` | `{"revision": n, "restore_data": true}` |
| POST | `/v1/applications/:id/reconcile` | retry the current revision |
| POST | `/v1/applications/:id/clone` | `{"app_id", "name", "slug", "domains", "copy_secrets"}` |
| DELETE | `/v1/applications/:id/releases/:release` | only if no retained revision uses it |
| GET, POST | `/v1/backups` | list, or take a database backup now |
| GET | `/v1/applications/:id/status` | live status with CPU and memory |
| GET | `/v1/applications/:id/logs?tail=200` | container logs |
| GET | `/v1/applications/:id/storage` | data size and snapshots |
| POST | `/v1/applications/:id/restart` | |
| POST | `/v1/applications/:id/snapshots` | `{"reason": "..."}` |
| POST | `/v1/applications/:id/snapshots/:snapshot/restore` | |
| POST | `/v1/applications/:id/data/reset` | `{"snapshot_first": true}` |
| GET | `/v1/applications/:id/releases` | |
| POST | `/v1/applications/:id/releases/image` | `{"image", "digest", "version"}` |
| POST | `/v1/applications/:id/releases/archive?kind=static\|source&sha256=…&version=…` | ZIP body |
| GET | `/v1/applications/:id/secrets` | names only |
| PUT, DELETE | `/v1/applications/:id/secrets/:NAME` | `{"value": "..."}` |
| GET | `/v1/applications/:id/jobs`, `/v1/jobs` | newest first |
| GET | `/v1/jobs/:id`, `/v1/jobs/:id/events?after=&limit=` | |
| POST | `/v1/jobs/:id/cancel` | |
| POST | `/v1/cleanup` | |

## CLI

The same binary is the client. Run `dendrophylax help` for the full list.

```sh
sudo dendrophylax status
sudo dendrophylax release app_… image ghcr.io/vysciera/flowerpress:1.4 --version 1.4
sudo dendrophylax release app_… static dist.zip --version 2026-12-11
echo -n 's3cret' | sudo dendrophylax secret app_… set DATABASE_PASSWORD
sudo dendrophylax apply app_… spec.json
sudo dendrophylax job <job-id> wait
sudo dendrophylax app app_… logs 100
sudo dendrophylax rollback app_… 3
```

## On the Pi

On a fresh 64-bit Raspberry Pi OS Lite, one command installs everything:
Docker CE, Dendrophylax, Caddy and [Cypress](https://github.com/vysciera/cypress).

```sh
curl -fsSL https://raw.githubusercontent.com/vysciera/dendrophylax/main/deploy/install-pi.sh \
  | sudo DOMAIN=apps.example.com EMAIL=you@example.com sh
```

`deploy/install-pi.sh` does the following:

- Installs Docker CE when the installed Docker is older than API 1.44, and
  enables the memory cgroup that Pi kernels leave off.
- Checks both repositories out under `/opt/neworigami`.
- Builds `dendrophylax-static:local` from `Dockerfile.static`. The Rust compile
  runs inside Docker, with temporary swap and fewer jobs on small Pis. It then
  copies the same binary out for the host.
- Builds `cypress:local`.
- Writes `/etc/dendrophylax/dendrophylax.env`, the secret key, the Caddyfile
  (with the ACME email) and a Cypress setup token.
- Starts the `dendrophylax-caddy` container, the systemd unit (with paths under
  `APPS_ROOT`), the `cypress` container and the health timer.
- Prints the setup token and the DNS and port-forwarding steps.

`APPS_ROOT` is `/srv/nvme/apps` when `/srv/nvme` is mounted, and `/srv/apps`
otherwise. Rerunning the script updates and restarts everything with the
settings already stored.

Cypress runs on the `dendrophylax-proxy` network as `cypress:8080`. It reaches
the API socket through the `dendrophylax` group (`DENDROPHYLAX_SOCKET_GID`).

`deploy/bootstrap-pi.sh` is the older path for a host where the binary was
built with `cargo build --release` on the host itself.

Files on the host, under `DENDROPHYLAX_DATA_ROOT` (`/srv/nvme/apps/dendrophylax`):

```text
applications/<id>/data/                persistent data
applications/<id>/snapshots/<id>.tar.gz
applications/<id>/secrets/<generation>/
releases/<id>/<release>/site/          static release
releases/<id>/<release>/source.zip     source release
staging/  builds/
```

## Development

```sh
cargo test     # Docker, Caddy and builds are faked; no daemon needed
cargo clippy --all-targets
```

Docker sits behind a trait with an in-memory fake (`docker::fake`); the real
Engine API client is tested against a fake daemon on a Unix socket, and the
binary end to end in `tests/daemon.rs`.
