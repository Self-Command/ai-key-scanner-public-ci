-- Durable validation outbox (Task 5.5 follow-up).
--
-- Validation used to be an in-process pull over only `running` runs.  A stopped
-- or completed run therefore stranded its findings, and an API restart lost
-- any in-flight probe.  This table is the PostgreSQL-backed queue: the finding
-- insert and the enqueue share one transaction, workers claim rows with
-- `FOR UPDATE SKIP LOCKED`, and a lease makes every claim recoverable after a
-- crash.

CREATE TABLE IF NOT EXISTS validationjob (
    id           BIGSERIAL PRIMARY KEY,
    finding_id   BIGINT NOT NULL UNIQUE REFERENCES finding(id) ON DELETE CASCADE,
    run_id       TEXT NOT NULL,
    state        TEXT NOT NULL DEFAULT 'queued'
        CHECK (state IN ('queued', 'claimed', 'done', 'dead')),
    attempts     INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 3,
    available_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_until  TIMESTAMPTZ,
    claimed_by   TEXT NOT NULL DEFAULT '',
    last_error   TEXT NOT NULL DEFAULT '',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS ix_validationjob_ready
    ON validationjob (state, available_at, id);

CREATE INDEX IF NOT EXISTS ix_validationjob_lease
    ON validationjob (state, lease_until);

CREATE INDEX IF NOT EXISTS ix_validationjob_run
    ON validationjob (run_id, state);
