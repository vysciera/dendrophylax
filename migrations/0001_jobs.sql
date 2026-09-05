CREATE TABLE jobs (
    id          TEXT PRIMARY KEY NOT NULL,
    kind        TEXT NOT NULL,

    status      TEXT NOT NULL DEFAULT 'queued'
                CHECK (
                    status IN (
                        'queued',
                        'running',
                        'succeeded',
                        'failed',
                        'cancelled'
                    )
                ),

    payload     TEXT NOT NULL DEFAULT '{}',

    attempts    INTEGER NOT NULL DEFAULT 0
                CHECK (attempts >= 0),

    last_error  TEXT,

    created_at  INTEGER NOT NULL DEFAULT (unixepoch()),
    started_at  INTEGER,
    finished_at INTEGER
);

CREATE INDEX idx_jobs_status_created_at
ON jobs(status, created_at);

CREATE TABLE job_events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id     TEXT NOT NULL,
    event      TEXT NOT NULL,
    message    TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),

    FOREIGN KEY (job_id)
        REFERENCES jobs(id)
        ON DELETE CASCADE
);

CREATE INDEX idx_job_events_job_id
ON job_events(job_id, created_at);
