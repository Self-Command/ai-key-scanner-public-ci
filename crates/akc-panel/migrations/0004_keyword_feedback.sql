-- Keyword feedback and latest-validation projection.
--
-- `keywordfeedback` is the durable outbox for validation outcomes.  The
-- exporter appends it to the per-scan-mode JSONL consumed by the CLI; the
-- `keywordstat` validation columns are a derived, revision-guarded view.

ALTER TABLE keywordstat
    ADD COLUMN IF NOT EXISTS invalid integer NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS unverifiable integer NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS validation_done integer NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS failure_timeouts integer NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS family_key text NOT NULL DEFAULT '',
    ADD COLUMN IF NOT EXISTS validation_revision bigint NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS legacy_validation boolean NOT NULL DEFAULT true;

-- Older rows used `validated` as the number of successful validation
-- observations.  Preserve that denominator instead of turning 3/5 into 3/0.
UPDATE keywordstat
   SET validation_done = validated
 WHERE validation_done = 0
   AND validated > 0;

CREATE TABLE IF NOT EXISTS keywordfeedback (
    id           bigserial PRIMARY KEY,
    event_key    text NOT NULL,
    run_id       text NOT NULL,
    finding_id   bigint NOT NULL,
    discovery_query text NOT NULL,
    family_key   text NOT NULL,
    status       text NOT NULL,
    bucket       text NOT NULL,
    generation   bigint NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    exported_at  timestamptz,
    CONSTRAINT uq_keywordfeedback_event_key UNIQUE (event_key),
    CONSTRAINT ck_keywordfeedback_bucket
        CHECK (bucket IN ('valid', 'invalid', 'unverifiable'))
);

CREATE INDEX IF NOT EXISTS ix_keywordfeedback_pending
    ON keywordfeedback (id)
    WHERE exported_at IS NULL;
CREATE INDEX IF NOT EXISTS ix_keywordfeedback_run_query
    ON keywordfeedback (run_id, discovery_query);
