-- Parallel-pipeline infrastructure (Phase 0/1, Task 1).
--
-- Authoritative DDL: `docs/DESIGN-PARALLEL-PIPELINE.md` 附录 A (§18) plus the
-- per-stage tables from §3 (unified queue), §5 (validation groups), §6 (manual
-- requests), §11 (event outbox) and §12 (rate limits/budgets/slots).  The
-- engineering contract is `docs/SPEC-PARALLEL-PIPELINE.md` §4.
--
-- The migration is transactional: sqlx applies each `migrations/*.sql` file in
-- one transaction, so a failure leaves the schema at `0002`.
--
-- Idempotency notes where 附录 A disagrees with the actual `0001` schema:
--   * `scanrun.deleted_at` already exists in `0001`.  It is NOT re-added; only
--     the status CHECK is widened to `deleted` so the `deleted_at`-derived
--     terminal state is representable.
--   * Every CREATE uses IF NOT EXISTS and every ADD COLUMN is guarded, so a
--     database that already ran parts of this DDL by hand still migrates.
--   * `uuid` primary keys use the built-in `gen_random_uuid()` (PostgreSQL 13+),
--     not the `pgcrypto` extension.

-- ---------------------------------------------------------------------------
-- A. Business-table alters (附录 A)
-- ---------------------------------------------------------------------------

-- The report lifecycle (§7): a single report job per run is re-armed by bumping
-- `report_revision` and setting `report_dirty`; `next_event_seq` allocates the
-- `runevent.seq` of the outbox dispatcher (§11).
ALTER TABLE scanrun ADD COLUMN IF NOT EXISTS stop_requested_at timestamptz;
ALTER TABLE scanrun ADD COLUMN IF NOT EXISTS report_revision bigint NOT NULL DEFAULT 0;
ALTER TABLE scanrun ADD COLUMN IF NOT EXISTS report_dirty boolean NOT NULL DEFAULT false;
ALTER TABLE scanrun ADD COLUMN IF NOT EXISTS next_event_seq bigint NOT NULL DEFAULT 0;
ALTER TABLE scanrun ADD COLUMN IF NOT EXISTS pipeline_mode text NOT NULL DEFAULT 'legacy'
  CONSTRAINT ck_scanrun_pipeline_mode CHECK (pipeline_mode IN ('legacy','queue'));

-- Old runs stay 'legacy'; new runs are created as 'queue'.  A job's
-- `pipeline_mode` must match its run's, so the default must not be 'queue'.
ALTER TABLE scanrun DROP CONSTRAINT IF EXISTS ck_scanrun_status;
ALTER TABLE scanrun ADD CONSTRAINT ck_scanrun_status
  CHECK (status IN ('queued','running','stopping','completed','partial',
                    'failed','stopped','deleted'));

-- Gate 6 of the acceptance list (§16.6): canary findings never enter a
-- validation group.  `path_hash` is part of the filter job payload (§3).
ALTER TABLE finding ADD COLUMN IF NOT EXISTS is_canary boolean NOT NULL DEFAULT false;
ALTER TABLE finding ADD COLUMN IF NOT EXISTS path_hash text NOT NULL DEFAULT '';

-- Fencing generation for validation writes (§5): only a strictly higher
-- generation may overwrite an existing record.
ALTER TABLE validationrecord ADD COLUMN IF NOT EXISTS applied_generation bigint NOT NULL DEFAULT 0;
-- One validation record per finding globally.  Older rows may hold one record
-- per (run_id, finding_id); keep the newest id and drop the rest so the unique
-- index can be built.
DELETE FROM validationrecord a USING validationrecord b
 WHERE a.finding_id = b.finding_id
   AND a.finding_id IS NOT NULL
   AND a.id < b.id;
CREATE UNIQUE INDEX IF NOT EXISTS uq_validationrecord_finding ON validationrecord(finding_id);

-- RBAC (§13): admin/operator/viewer, and the audit actor.
ALTER TABLE "user" ADD COLUMN IF NOT EXISTS role text NOT NULL DEFAULT 'viewer'
  CONSTRAINT ck_user_role CHECK (role IN ('admin','operator','viewer'));
-- The 0.3.0 default administrator keeps its rights after the migration; a
-- custom administrator name is promoted by the startup bootstrap instead.
UPDATE "user" SET role = 'admin' WHERE username = 'admin';
ALTER TABLE auditlog ADD COLUMN IF NOT EXISTS actor_user_id bigint;
CREATE INDEX IF NOT EXISTS ix_auditlog_actor ON auditlog(actor_user_id, created_at);

-- ---------------------------------------------------------------------------
-- B. Unified queue (§3)
-- ---------------------------------------------------------------------------
-- scan/filter/report jobs share one table.  `claim_token` + `lease_epoch` fence
-- every claim: a stale worker's renew/finish/fail sees rowcount 0 (§10.1).
CREATE TABLE IF NOT EXISTS pipelinejob (
  id bigserial PRIMARY KEY,
  run_id text NOT NULL,
  pipeline_mode text NOT NULL DEFAULT 'queue'
    CONSTRAINT ck_pipelinejob_pipeline_mode CHECK (pipeline_mode IN ('legacy','queue')),
  stage text NOT NULL CONSTRAINT ck_pipelinejob_stage CHECK (stage IN ('scan','filter','report')),
  dedupe_key text NOT NULL,
  payload jsonb NOT NULL,
  priority int NOT NULL DEFAULT 100,
  state text NOT NULL DEFAULT 'queued'
    CONSTRAINT ck_pipelinejob_state CHECK (state IN ('queued','claimed','done','dead','cancelled')),
  cancel_requested_at timestamptz,
  claim_token uuid,
  lease_epoch bigint NOT NULL DEFAULT 0,
  delivery_attempts int NOT NULL DEFAULT 0,
  failure_attempts int NOT NULL DEFAULT 0,
  max_deliveries int NOT NULL DEFAULT 5,
  max_failures int NOT NULL DEFAULT 3,
  available_at timestamptz NOT NULL DEFAULT now(),
  lease_until timestamptz,
  claimed_by text NOT NULL DEFAULT '',
  last_error text NOT NULL DEFAULT '',
  error_class text NOT NULL DEFAULT '',
  dead_at timestamptz,
  replay_of bigint,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT uq_scan_run_stage_dedupe UNIQUE (stage, dedupe_key)
);

-- Ready scan (§10.1 claim order), lease renewal, per-run drain/aggregation,
-- dead-letter listing and the reaper all read this table.
CREATE INDEX IF NOT EXISTS ix_pipelinejob_ready
  ON pipelinejob(stage, pipeline_mode, state, available_at, priority, id);
CREATE INDEX IF NOT EXISTS ix_pipelinejob_lease
  ON pipelinejob(stage, lease_until) WHERE state='claimed';
CREATE INDEX IF NOT EXISTS ix_pipelinejob_run
  ON pipelinejob(run_id, stage, state, id);
CREATE INDEX IF NOT EXISTS ix_pipelinejob_dead
  ON pipelinejob(stage, state, updated_at) WHERE state='dead';
CREATE INDEX IF NOT EXISTS ix_pipelinejob_reap
  ON pipelinejob(stage, state, delivery_attempts, lease_until)
  WHERE state IN ('queued','claimed');

-- ---------------------------------------------------------------------------
-- C. Validation groups (§5)
-- ---------------------------------------------------------------------------
-- A group probes one credential once (`base_key`) and fans the result out to
-- every member finding.  `probe_group = base_key:generation` is the globally
-- unique probe identity; `generation` is a global sequence so a later manual
-- group always outranks an automatic one.
CREATE SEQUENCE IF NOT EXISTS validation_generation_seq;

CREATE TABLE IF NOT EXISTS validationgroup (
  id bigserial PRIMARY KEY,
  base_key text NOT NULL,
  generation bigint NOT NULL,
  probe_group text NOT NULL CONSTRAINT uq_validationgroup_probe_group UNIQUE,
  pipeline_mode text NOT NULL DEFAULT 'queue',
  provider text NOT NULL,
  fingerprint text NOT NULL,
  route_options_hash text NOT NULL,
  route_context_hash text NOT NULL,
  mode text NOT NULL CONSTRAINT ck_validationgroup_mode CHECK (mode IN ('auto','manual')),
  manual_request_id bigint,
  priority int NOT NULL DEFAULT 100,
  member_revision bigint NOT NULL DEFAULT 0,
  state text NOT NULL DEFAULT 'queued'
    CONSTRAINT ck_validationgroup_state CHECK (state IN ('queued','claimed','done','dead','cancelled')),
  cancel_requested_at timestamptz,
  claim_token uuid,
  lease_epoch bigint NOT NULL DEFAULT 0,
  delivery_attempts int NOT NULL DEFAULT 0,
  failure_attempts int NOT NULL DEFAULT 0,
  max_deliveries int NOT NULL DEFAULT 5,
  max_failures int NOT NULL DEFAULT 3,
  available_at timestamptz NOT NULL DEFAULT now(),
  lease_until timestamptz,
  claimed_by text NOT NULL DEFAULT '',
  last_error text NOT NULL DEFAULT '',
  error_class text NOT NULL DEFAULT '',
  dead_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);

-- At most one active group per base_key: the concurrent-filter race in the
-- acceptance list (§16.3) is closed by this partial unique index, not by an
-- application-level check.
CREATE UNIQUE INDEX IF NOT EXISTS uq_validationgroup_active_base
  ON validationgroup(base_key) WHERE state IN ('queued','claimed');
CREATE INDEX IF NOT EXISTS ix_validationgroup_ready
  ON validationgroup(pipeline_mode, state, available_at, priority, id);
CREATE INDEX IF NOT EXISTS ix_validationgroup_lease
  ON validationgroup(lease_until) WHERE state='claimed';

-- Members may span runs (one credential, many findings); the primary key is the
-- (group_id, finding_id) pair so re-adding a finding is a no-op.
CREATE TABLE IF NOT EXISTS validationmember (
  group_id bigint NOT NULL REFERENCES validationgroup(id) ON DELETE CASCADE,
  finding_id bigint NOT NULL REFERENCES finding(id) ON DELETE CASCADE,
  run_id text NOT NULL,
  state text NOT NULL DEFAULT 'queued'
    CONSTRAINT ck_validationmember_state CHECK (state IN ('queued','done','cancelled')),
  cancel_requested_at timestamptz,
  applied_generation bigint NOT NULL DEFAULT 0,
  PRIMARY KEY (group_id, finding_id)
);
CREATE INDEX IF NOT EXISTS ix_validationmember_finding ON validationmember(finding_id, state);
CREATE INDEX IF NOT EXISTS ix_validationmember_run ON validationmember(run_id, state);

-- ---------------------------------------------------------------------------
-- D. Manual verification requests (§6)
-- ---------------------------------------------------------------------------
-- The whole request (endpoint/headers/key) is encrypted as one blob; the TTL,
-- single use and group link live in clear text.
CREATE TABLE IF NOT EXISTS manualrequest (
  id bigserial PRIMARY KEY,
  group_id bigint NOT NULL REFERENCES validationgroup(id) ON DELETE CASCADE,
  options_encrypted text NOT NULL,
  options_fingerprint text NOT NULL,
  state text NOT NULL DEFAULT 'pending'
    CONSTRAINT ck_manualrequest_state CHECK (state IN ('pending','consumed','done','expired')),
  expires_at timestamptz NOT NULL,
  consumed_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS ix_manualrequest_expiry ON manualrequest(state, expires_at);
CREATE INDEX IF NOT EXISTS ix_manualrequest_group ON manualrequest(group_id);

-- ---------------------------------------------------------------------------
-- E. Event outbox (§11)
-- ---------------------------------------------------------------------------
-- Business transactions insert here; the single dispatcher writer moves rows
-- into `runevent` with `ON CONFLICT DO NOTHING` on (run_id, outbox_seq).
CREATE TABLE IF NOT EXISTS eventoutbox (
  seq bigserial PRIMARY KEY,
  run_id text NOT NULL,
  event text NOT NULL,
  payload jsonb NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  published_at timestamptz
);
CREATE INDEX IF NOT EXISTS ix_eventoutbox_pending ON eventoutbox(seq) WHERE published_at IS NULL;

ALTER TABLE runevent ADD COLUMN IF NOT EXISTS outbox_seq bigint;
CREATE UNIQUE INDEX IF NOT EXISTS uq_runevent_outbox ON runevent(run_id, outbox_seq);
-- Rewritten events carry an outbox_seq while live events (which allocate
-- `seq` directly) do not; a half-written pair must not exist.
ALTER TABLE runevent DROP CONSTRAINT IF EXISTS ck_runevent_outbox_seq_pair;
ALTER TABLE runevent ADD CONSTRAINT ck_runevent_outbox_seq_pair
  CHECK (outbox_seq IS NULL OR outbox_seq > 0);

-- ---------------------------------------------------------------------------
-- F. Read models and ops (§7, §9, §10.3)
-- ---------------------------------------------------------------------------

-- Atomic "latest" pointer for the six report artifacts.  The CAS
-- `ON CONFLICT DO UPDATE ... WHERE generation < EXCLUDED.generation` uses the
-- primary key and the `generation` column.
CREATE TABLE IF NOT EXISTS run_report_latest (
  run_id text PRIMARY KEY,
  generation bigint NOT NULL,
  path text NOT NULL,
  content_hash text NOT NULL,
  updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS run_owner_counter (
  run_id text NOT NULL,
  owner text NOT NULL,
  accepted int NOT NULL DEFAULT 0,
  PRIMARY KEY (run_id, owner)
);

-- Per-repo discovery/scan progress; the `status, count(*)` gate reads it.
CREATE TABLE IF NOT EXISTS run_repo_state (
  run_id text NOT NULL,
  repo_key text NOT NULL,
  status text NOT NULL
    CONSTRAINT ck_run_repo_state_status CHECK (status IN ('queued','scanning','done','failed','skipped')),
  parsed jsonb NOT NULL DEFAULT '{}',
  updated_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (run_id, repo_key)
);
CREATE INDEX IF NOT EXISTS ix_run_repo_state_status ON run_repo_state(run_id, status);

-- Stage write-model with the finalizer gate (`finalized`/`finalized_reason`).
CREATE TABLE IF NOT EXISTS run_metrics (
  run_id text PRIMARY KEY,
  counters jsonb NOT NULL DEFAULT '{}',
  coverage jsonb NOT NULL DEFAULT '{}',
  keyword_engine jsonb NOT NULL DEFAULT '{}',
  finalized boolean NOT NULL DEFAULT false,
  finalized_reason text NOT NULL DEFAULT '',
  updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS worker_heartbeat (
  worker_id text PRIMARY KEY,
  stage text NOT NULL,
  host text NOT NULL DEFAULT '',
  pid int NOT NULL DEFAULT 0,
  last_seen timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS ix_worker_heartbeat_stage ON worker_heartbeat(stage, last_seen);

-- Resumable batched backfill (§14): `last_id` plus a state machine under an
-- advisory lock.
CREATE TABLE IF NOT EXISTS backfill_progress (
  name text PRIMARY KEY,
  last_id bigint NOT NULL DEFAULT 0,
  state text NOT NULL DEFAULT 'running'
    CONSTRAINT ck_backfill_progress_state CHECK (state IN ('running','done','failed')),
  detail text NOT NULL DEFAULT '',
  updated_at timestamptz NOT NULL DEFAULT now()
);

-- Envelope-encryption sentinel (§13): the startup probe decrypts this row and
-- fails fast when the key ring cannot open it.  Singleton, like the clone
-- semaphore configuration below.
CREATE TABLE IF NOT EXISTS sentinel (
  id int PRIMARY KEY DEFAULT 1 CONSTRAINT ck_sentinel_singleton CHECK (id = 1),
  ciphertext text NOT NULL,
  key_id text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS key_error (
  id bigserial PRIMARY KEY,
  source_table text NOT NULL,
  source_id text NOT NULL,
  key_id text NOT NULL DEFAULT '',
  error text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);

-- ---------------------------------------------------------------------------
-- G. Rate limits, budgets and concurrency slots (§12)
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS rate_limit (
  scope text PRIMARY KEY,
  tokens double precision NOT NULL,
  refill_per_sec double precision NOT NULL,
  burst double precision NOT NULL,
  next_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS validation_budget (
  day date NOT NULL,
  provider text NOT NULL,
  used int NOT NULL DEFAULT 0,
  "limit" int NOT NULL,
  PRIMARY KEY (day, provider)
);

-- A budget reservation is the unit that must be consumed or refunded; the
-- leases keep it recoverable after a worker kill.
CREATE TABLE IF NOT EXISTS budget_reservation (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  day date NOT NULL,
  provider text NOT NULL,
  group_id bigint NOT NULL,
  owner_worker_id text NOT NULL,
  state text NOT NULL
    CONSTRAINT ck_budget_reservation_state CHECK (state IN ('reserved','consumed','refunded')),
  expires_at timestamptz NOT NULL,
  lease_until timestamptz NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS ix_budget_reservation_expiry ON budget_reservation(state, expires_at);
CREATE INDEX IF NOT EXISTS ix_budget_reservation_owner ON budget_reservation(owner_worker_id, lease_until);

CREATE TABLE IF NOT EXISTS provider_slot (
  provider text PRIMARY KEY,
  max_inflight int NOT NULL,
  updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS clone_semaphore (
  id int PRIMARY KEY DEFAULT 1 CONSTRAINT ck_clone_semaphore_singleton CHECK (id = 1),
  max_inflight int NOT NULL,
  updated_at timestamptz NOT NULL DEFAULT now()
);

-- One lease row per held provider/clone slot; expired rows are deleted and the
-- count decides acquisition.
CREATE TABLE IF NOT EXISTS slot_lease (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  resource text NOT NULL,
  owner_worker_id text NOT NULL,
  lease_until timestamptz NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS ix_slot_lease_resource ON slot_lease(resource, lease_until);

-- ---------------------------------------------------------------------------
-- H. Retention scanning (§13: done 30 days, dead letters 90 days)
-- ---------------------------------------------------------------------------
CREATE INDEX IF NOT EXISTS ix_pipelinejob_retention
  ON pipelinejob(state, updated_at) WHERE state IN ('done','dead','cancelled');
CREATE INDEX IF NOT EXISTS ix_validationgroup_retention
  ON validationgroup(state, updated_at) WHERE state IN ('done','dead','cancelled');
CREATE INDEX IF NOT EXISTS ix_eventoutbox_published
  ON eventoutbox(published_at) WHERE published_at IS NOT NULL;
