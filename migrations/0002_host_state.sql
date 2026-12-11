-- Replaces the first jobs schema (no jobs had run in production) and adds the
-- host state Dendrophylax owns: specs and their revisions, releases, secrets,
-- snapshots and pulled images.

DROP TABLE IF EXISTS job_events;
DROP TABLE IF EXISTS jobs;

CREATE TABLE jobs (
    -- UUID v7: identifiers sort by creation time, so ORDER BY id is FIFO.
    id               TEXT PRIMARY KEY NOT NULL,
    kind             TEXT NOT NULL
                     CHECK (kind IN ('reconcile', 'restart', 'snapshot', 'restore', 'reset_data', 'cleanup')),
    app_id           TEXT,
    status           TEXT NOT NULL DEFAULT 'queued'
                     CHECK (status IN ('queued', 'running', 'succeeded', 'failed', 'cancelled')),
    payload          TEXT NOT NULL,
    heavy            INTEGER NOT NULL DEFAULT 0 CHECK (heavy IN (0, 1)),
    stage            TEXT NOT NULL DEFAULT 'queued',
    message          TEXT NOT NULL DEFAULT 'queued',
    error            TEXT,
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    attempts         INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    result           TEXT,
    created_at       INTEGER NOT NULL,
    started_at       INTEGER,
    finished_at      INTEGER
);

CREATE INDEX idx_jobs_status ON jobs(status, id);
CREATE INDEX idx_jobs_app ON jobs(app_id, id);

CREATE TABLE job_events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id     TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    level      TEXT NOT NULL CHECK (level IN ('info', 'error', 'output')),
    stage      TEXT NOT NULL DEFAULT '',
    message    TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_job_events_job ON job_events(job_id, id);

CREATE TABLE applications (
    id               TEXT PRIMARY KEY NOT NULL,
    current_revision INTEGER NOT NULL,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);

CREATE TABLE spec_revisions (
    app_id     TEXT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
    revision   INTEGER NOT NULL CHECK (revision > 0),
    spec       TEXT NOT NULL,
    release_id TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (app_id, revision)
);

CREATE TABLE releases (
    id         TEXT PRIMARY KEY NOT NULL,
    app_id     TEXT NOT NULL,
    kind       TEXT NOT NULL CHECK (kind IN ('static', 'image', 'source')),
    image      TEXT,
    digest     TEXT,
    version    TEXT,
    sha256     TEXT,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_releases_app ON releases(app_id, created_at);

CREATE TABLE secrets (
    app_id     TEXT NOT NULL,
    name       TEXT NOT NULL,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (app_id, name)
);

CREATE TABLE snapshots (
    id         TEXT PRIMARY KEY NOT NULL,
    app_id     TEXT NOT NULL,
    reason     TEXT NOT NULL,
    revision   INTEGER,
    release_id TEXT,
    size_bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_snapshots_app ON snapshots(app_id, id);

-- Images Dendrophylax pulled or built, so cleanup removes only its own.
CREATE TABLE images (
    reference   TEXT PRIMARY KEY NOT NULL,
    app_id      TEXT,
    recorded_at INTEGER NOT NULL
);
