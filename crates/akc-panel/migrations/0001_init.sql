-- Panel database schema (PostgreSQL 16) -- Task 1.6 / DESIGN.md 6.2 / SPEC.md 9.2.
--
-- 13 business tables: the nine 0.3.0 panel tables plus the four bab5024
-- verification tables.  `scanschedule` and `scantoken` are deliberately not
-- ported: scheduling is stored in `appsetting` and scan tokens live in
-- `credential`/configuration (DESIGN.md 6.2).  Migration bookkeeping belongs to
-- sqlx (`_sqlx_migrations`) and is therefore not a business table; this file is
-- append-only and must never be edited once released.
--
-- Type mapping (DESIGN.md 6.2):
--   * instants                       -> timestamptz (RFC 3339 aware UTC in the API)
--   * JSON payloads                  -> jsonb
--   * appsetting.value_json          -> text (Fernet ciphertext when encrypted)
--   * statuses / closed enums        -> text + CHECK
--   * business ids (run id, username)-> text; surrogate keys -> bigserial
--   * string-typed timestamps that 0.3.0 relied on stay text:
--     repository.created_at and keywordstat.last_hit
--
-- The fresh-schema defaults for JSON columns are the canonical empty object or
-- array instead of 0.3.0's empty string, because '' is not valid jsonb.  The
-- SQLite -> PostgreSQL importer must map '' to '{}'/'[]' (documented in the
-- task report).  Nullable *timestamptz* columns use NULL for 0.3.0's ''.

-- ---------------------------------------------------------------------------
-- 1. user -- panel login (0.3.0)
-- ---------------------------------------------------------------------------
CREATE TABLE "user" (
    id            bigserial PRIMARY KEY,
    username      text NOT NULL,
    password_hash text NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    last_login_at timestamptz,
    CONSTRAINT uq_user_username UNIQUE (username)
);

-- ---------------------------------------------------------------------------
-- 2. scanrun -- one panel-triggered scan run (0.3.0)
-- ---------------------------------------------------------------------------
CREATE TABLE scanrun (
    id            text PRIMARY KEY,
    status        text NOT NULL DEFAULT 'queued',
    params_json   jsonb NOT NULL DEFAULT '{}'::jsonb,
    run_dir       text NOT NULL DEFAULT '',
    out_dir       text NOT NULL DEFAULT '',
    state_db      text NOT NULL DEFAULT '',
    pid           integer,
    event_offset  bigint NOT NULL DEFAULT 0,
    exit_code     integer,
    error         text NOT NULL DEFAULT '',
    summary_json  jsonb NOT NULL DEFAULT '{}'::jsonb,
    progress_json jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at    timestamptz NOT NULL DEFAULT now(),
    started_at    timestamptz,
    finished_at   timestamptz,
    deleted_at    timestamptz,
    CONSTRAINT ck_scanrun_status CHECK (
        status IN ('queued', 'running', 'stopping', 'completed', 'partial', 'failed', 'stopped')
    )
);

CREATE INDEX ix_scanrun_status ON scanrun (status);
CREATE INDEX ix_scanrun_created_at ON scanrun (created_at);

-- ---------------------------------------------------------------------------
-- 3. runevent -- persisted scan events for SSE replay (0.3.0)
-- ---------------------------------------------------------------------------
CREATE TABLE runevent (
    id           bigserial PRIMARY KEY,
    run_id       text NOT NULL,
    seq          bigint NOT NULL DEFAULT 0,
    event        text NOT NULL DEFAULT '',
    payload_json jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at   timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT uq_run_event_seq UNIQUE (run_id, seq)
);

-- The coverage/detail read model aggregates one run's events by type; the
-- composite index serves both that query and run-only lookups (DESIGN.md 6.2).
CREATE INDEX ix_runevent_run_event ON runevent (run_id, event);

-- ---------------------------------------------------------------------------
-- 4. repository -- cross-run repository identity (bab5024)
-- ---------------------------------------------------------------------------
CREATE TABLE repository (
    id               bigserial PRIMARY KEY,
    repo_id          bigint,
    full_name        text NOT NULL,
    platform         text NOT NULL DEFAULT 'gitee',
    scheme           text NOT NULL DEFAULT 'https',
    host             text NOT NULL DEFAULT 'gitee.com',
    repo_key         text NOT NULL DEFAULT '',
    web_url          text NOT NULL DEFAULT '',
    clone_url        text NOT NULL DEFAULT '',
    created_at       text NOT NULL DEFAULT '',
    first_seen_at    timestamptz NOT NULL DEFAULT now(),
    stars            integer NOT NULL DEFAULT 0,
    forks            integer NOT NULL DEFAULT 0,
    fork             boolean NOT NULL DEFAULT false,
    source           text NOT NULL DEFAULT '',
    metadata_json    jsonb NOT NULL DEFAULT '{}'::jsonb,
    last_seen_run_id text NOT NULL DEFAULT '',
    CONSTRAINT uq_repository_identity UNIQUE (platform, scheme, host, repo_key)
);

CREATE INDEX ix_repository_full_name ON repository (full_name);
CREATE INDEX ix_repository_repo_id ON repository (repo_id);
CREATE INDEX ix_repository_repo_key ON repository (repo_key);
CREATE INDEX ix_repository_last_seen_run_id ON repository (last_seen_run_id);

-- ---------------------------------------------------------------------------
-- 5. finding -- one candidate occurrence (0.3.0 + bab5024 candidate fields)
-- ---------------------------------------------------------------------------
CREATE TABLE finding (
    id                    bigserial PRIMARY KEY,
    run_id                text NOT NULL,
    repo                  text NOT NULL DEFAULT '',
    platform              text NOT NULL DEFAULT 'gitee',
    scheme                text NOT NULL DEFAULT 'https',
    host                  text NOT NULL DEFAULT 'gitee.com',
    repo_id               bigint,
    repo_key              text NOT NULL DEFAULT '',
    web_url               text NOT NULL DEFAULT '',
    repo_source           text NOT NULL DEFAULT '',
    provider              text NOT NULL DEFAULT '',
    key_type              text NOT NULL DEFAULT '',
    status                text NOT NULL DEFAULT '',
    candidate_class       text NOT NULL DEFAULT 'UNCLASSIFIED',
    key_verdict           text NOT NULL DEFAULT '',
    context_class         text NOT NULL DEFAULT 'NONE',
    context_flags_json    jsonb NOT NULL DEFAULT '[]'::jsonb,
    candidate_reasons_json jsonb NOT NULL DEFAULT '[]'::jsonb,
    filter_version        text NOT NULL DEFAULT '',
    base_url_hint         text NOT NULL DEFAULT '',
    route_hint            text NOT NULL DEFAULT 'unknown',
    credential_id         bigint,
    credential_route_id   bigint,
    reasons_json          jsonb NOT NULL DEFAULT '[]'::jsonb,
    raw_key_encrypted     text NOT NULL DEFAULT '',
    line_text_encrypted   text NOT NULL DEFAULT '',
    masked_key            text NOT NULL DEFAULT '',
    fingerprint           text NOT NULL DEFAULT '',
    blob_oid              text NOT NULL DEFAULT '',
    source_ref            text NOT NULL DEFAULT '',
    source_ref_kind       text NOT NULL DEFAULT 'unknown',
    source_url            text NOT NULL DEFAULT '',
    path                  text NOT NULL DEFAULT '',
    line                  integer NOT NULL DEFAULT 0,
    scope                 text NOT NULL DEFAULT '',
    confidence            double precision NOT NULL DEFAULT 0.0,
    match_reason          text NOT NULL DEFAULT '',
    discovery_query       text NOT NULL DEFAULT '',
    validation_status     text NOT NULL DEFAULT '',
    validation_method     text NOT NULL DEFAULT '',
    quota_status          text NOT NULL DEFAULT '',
    quota_kind            text NOT NULL DEFAULT '',
    quota_raw             text NOT NULL DEFAULT '',
    state                 text NOT NULL DEFAULT 'new',
    created_at            timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT uq_finding_occurrence UNIQUE (run_id, fingerprint, repo, path, line, scope),
    CONSTRAINT ck_finding_state CHECK (
        state IN ('new', 'handled', 'ignored', 'false_positive')
    ),
    CONSTRAINT ck_finding_candidate_class CHECK (
        candidate_class IN ('UNCLASSIFIED', 'CONFIRMED_FAKE', 'CONTEXT_SUSPECT', 'CANDIDATE')
    ),
    CONSTRAINT ck_finding_key_verdict CHECK (
        key_verdict IN ('', 'FORMAT_VALID', 'FORMAT_INVALID', 'PLACEHOLDER', 'HEURISTIC_FAKE')
    ),
    CONSTRAINT ck_finding_context_class CHECK (
        context_class IN ('NONE', 'TEST_FIXTURE', 'EXAMPLE', 'DOC', 'BUILD', 'SUSPICIOUS')
    )
);

-- Findings list/dedupe query shapes (DESIGN.md 6.2).  Kept in this exact order:
-- the page filters by validation/quota status and orders by run recency.
CREATE INDEX ix_finding_validation_created ON finding (validation_status, created_at);
CREATE INDEX ix_finding_quota_created ON finding (quota_status, created_at);
CREATE INDEX ix_finding_provider_fingerprint ON finding (provider, fingerprint);
CREATE INDEX ix_finding_run_created ON finding (run_id, created_at);

-- ---------------------------------------------------------------------------
-- 6. validationrecord -- panel-facing validation result (0.3.0 + bab5024)
-- ---------------------------------------------------------------------------
CREATE TABLE validationrecord (
    id                bigserial PRIMARY KEY,
    run_id            text NOT NULL,
    finding_id        bigint,
    provider          text NOT NULL DEFAULT '',
    credential_id     bigint,
    route_id          bigint,
    cache_key         text NOT NULL DEFAULT '',
    status            text NOT NULL DEFAULT '',
    auth_status       text NOT NULL DEFAULT '',
    capability_status text NOT NULL DEFAULT '',
    method            text NOT NULL DEFAULT '',
    http_status       integer NOT NULL DEFAULT 0,
    endpoint          text NOT NULL DEFAULT '',
    latency_ms        integer NOT NULL DEFAULT 0,
    quota_limit       text NOT NULL DEFAULT '',
    quota_used        text NOT NULL DEFAULT '',
    quota_remaining   text NOT NULL DEFAULT '',
    quota_status      text NOT NULL DEFAULT '',
    quota_kind        text NOT NULL DEFAULT '',
    quota_raw         text NOT NULL DEFAULT '',
    attempts_json     jsonb NOT NULL DEFAULT '[]'::jsonb,
    error             text NOT NULL DEFAULT '',
    checked_at        timestamptz,
    -- Appended for bab5024 route evidence: never-probed routes are counted
    -- explicitly and must not be aggregated into INVALID (DESIGN.md 5.4, G7).
    unprobed_routes   integer NOT NULL DEFAULT 0,
    CONSTRAINT uq_validation_finding UNIQUE (run_id, finding_id),
    CONSTRAINT ck_validationrecord_auth_status CHECK (
        auth_status IN ('', 'AUTH_VALID', 'AUTH_INVALID', 'AUTH_FORBIDDEN', 'AUTH_UNCHECKED')
    ),
    CONSTRAINT ck_validationrecord_capability_status CHECK (
        capability_status IN (
            '', 'CAPABILITY_OK', 'CAPABILITY_RESTRICTED',
            'CAPABILITY_NOT_APPLICABLE', 'CAPABILITY_UNPROVEN'
        )
    ),
    CONSTRAINT ck_validationrecord_unprobed_routes CHECK (unprobed_routes >= 0)
);

CREATE INDEX ix_validationrecord_run_id ON validationrecord (run_id);
CREATE INDEX ix_validationrecord_finding_id ON validationrecord (finding_id);
CREATE INDEX ix_validationrecord_cache_key ON validationrecord (cache_key);

-- ---------------------------------------------------------------------------
-- 7. keywordstat -- per-run keyword feedback (0.3.0)
-- ---------------------------------------------------------------------------
CREATE TABLE keywordstat (
    id          bigserial PRIMARY KEY,
    run_id      text NOT NULL,
    platform    text NOT NULL DEFAULT 'gitee',
    query       text NOT NULL DEFAULT '',
    score       double precision NOT NULL DEFAULT 0.0,
    runs        integer NOT NULL DEFAULT 0,
    hits        integer NOT NULL DEFAULT 0,
    scans       integer NOT NULL DEFAULT 0,
    survivors   integer NOT NULL DEFAULT 0,
    validated   integer NOT NULL DEFAULT 0,
    valid       integer NOT NULL DEFAULT 0,
    high_value  integer NOT NULL DEFAULT 0,
    cooldown    integer NOT NULL DEFAULT 0,
    last_hit    text NOT NULL DEFAULT '',
    recent_json jsonb NOT NULL DEFAULT '[]'::jsonb,
    CONSTRAINT uq_keyword_run_query UNIQUE (run_id, query)
);

-- ---------------------------------------------------------------------------
-- 8. auditlog -- security-relevant actions (0.3.0)
-- ---------------------------------------------------------------------------
CREATE TABLE auditlog (
    id           bigserial PRIMARY KEY,
    action       text NOT NULL,
    target       text NOT NULL DEFAULT '',
    ip           text NOT NULL DEFAULT '',
    user_agent   text NOT NULL DEFAULT '',
    payload_json jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX ix_auditlog_created_at ON auditlog (created_at);

-- ---------------------------------------------------------------------------
-- 9. appsetting -- panel settings (0.3.0)
-- ---------------------------------------------------------------------------
-- `value_json` stays text on purpose: it stores either a JSON string or a
-- Fernet ciphertext, and only `encrypted = true` values are encrypted.
CREATE TABLE appsetting (
    key         text PRIMARY KEY,
    value_json  text NOT NULL DEFAULT '',
    encrypted   boolean NOT NULL DEFAULT false,
    updated_at  timestamptz NOT NULL DEFAULT now()
);

-- ---------------------------------------------------------------------------
-- 10. credential -- deduplicated key material (bab5024 verification layer)
-- ---------------------------------------------------------------------------
-- bab5024's identity column is named `family` (the canonical provider family;
-- see PROVIDER_FAMILIES / canonical_family), so the unique key is
-- (family, fingerprint) -- not a literal `provider` column.
CREATE TABLE credential (
    id                      bigserial PRIMARY KEY,
    family                  text NOT NULL DEFAULT '',
    fingerprint             text NOT NULL DEFAULT '',
    key_type                text NOT NULL DEFAULT '',
    raw_key_encrypted       text NOT NULL DEFAULT '',
    detected_provider       text NOT NULL DEFAULT '',
    observed_providers_json jsonb NOT NULL DEFAULT '[]'::jsonb,
    first_seen_at           timestamptz NOT NULL DEFAULT now(),
    last_seen_at            timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT uq_credential_family_key UNIQUE (family, fingerprint)
);

CREATE INDEX ix_credential_fingerprint ON credential (fingerprint);

-- ---------------------------------------------------------------------------
-- 11. credentialroute -- one way to probe a credential (bab5024)
-- ---------------------------------------------------------------------------
CREATE TABLE credentialroute (
    id                     bigserial PRIMARY KEY,
    credential_id          bigint NOT NULL,
    preset_id              text NOT NULL DEFAULT '',
    provider_id            text NOT NULL DEFAULT '',
    region                 text NOT NULL DEFAULT '',
    plan                   text NOT NULL DEFAULT '',
    protocol               text NOT NULL DEFAULT '',
    base_url               text NOT NULL DEFAULT '',
    route_origin           text NOT NULL DEFAULT 'official',
    auth_endpoint          text NOT NULL DEFAULT '',
    models_endpoint        text NOT NULL DEFAULT '',
    models_unauthenticated boolean NOT NULL DEFAULT false,
    supported              boolean NOT NULL DEFAULT true,
    adapter_version        text NOT NULL DEFAULT 'v2',
    route_key              text NOT NULL DEFAULT '',
    CONSTRAINT uq_credential_route_key UNIQUE (route_key),
    CONSTRAINT ck_credentialroute_route_origin CHECK (
        route_origin IN ('official', 'relay', 'manual')
    )
);

CREATE INDEX ix_credentialroute_credential_id ON credentialroute (credential_id);
CREATE INDEX ix_credentialroute_preset_id ON credentialroute (preset_id);

-- ---------------------------------------------------------------------------
-- 12. verificationevidence -- reusable per-route evidence (bab5024)
-- ---------------------------------------------------------------------------
CREATE TABLE verificationevidence (
    id                        bigserial PRIMARY KEY,
    credential_id             bigint NOT NULL,
    route_id                  bigint NOT NULL,
    cache_key                 text NOT NULL,
    options_fingerprint       text NOT NULL DEFAULT '',
    adapter_version           text NOT NULL DEFAULT 'v2',
    evidence_version          text NOT NULL DEFAULT '1',
    method                    text NOT NULL DEFAULT '',
    endpoint                  text NOT NULL DEFAULT '',
    http_status               integer NOT NULL DEFAULT 0,
    latency_ms                integer NOT NULL DEFAULT 0,
    auth_status               text NOT NULL DEFAULT '',
    capability_status         text NOT NULL DEFAULT '',
    quota_status              text NOT NULL DEFAULT '',
    quota_limit               text NOT NULL DEFAULT '',
    quota_used                text NOT NULL DEFAULT '',
    quota_remaining           text NOT NULL DEFAULT '',
    quota_kind                text NOT NULL DEFAULT '',
    quota_raw                 text NOT NULL DEFAULT '',
    attempts_json             jsonb NOT NULL DEFAULT '[]'::jsonb,
    response_preview_redacted text NOT NULL DEFAULT '',
    error_redacted            text NOT NULL DEFAULT '',
    checked_at                timestamptz,
    expires_at                timestamptz,
    CONSTRAINT uq_verification_evidence_cache_key UNIQUE (cache_key),
    CONSTRAINT ck_verificationevidence_auth_status CHECK (
        auth_status IN ('', 'AUTH_VALID', 'AUTH_INVALID', 'AUTH_FORBIDDEN', 'AUTH_UNCHECKED')
    ),
    CONSTRAINT ck_verificationevidence_capability_status CHECK (
        capability_status IN (
            '', 'CAPABILITY_OK', 'CAPABILITY_RESTRICTED',
            'CAPABILITY_NOT_APPLICABLE', 'CAPABILITY_UNPROVEN'
        )
    ),
    CONSTRAINT ck_verificationevidence_quota_status CHECK (
        quota_status IN (
            '', 'QUOTA_HAS', 'QUOTA_ZERO', 'QUOTA_EXHAUSTED',
            'QUOTA_NOT_APPLICABLE', 'QUOTA_NOT_RETURNED', 'QUOTA_QUERY_FAILED'
        )
    )
);

CREATE INDEX ix_verificationevidence_credential_id ON verificationevidence (credential_id);
CREATE INDEX ix_verificationevidence_route_id ON verificationevidence (route_id);
CREATE INDEX ix_verificationevidence_expires_at ON verificationevidence (expires_at);

-- ---------------------------------------------------------------------------
-- 13. modelcatalogcache -- discovered model lists per route (bab5024)
-- ---------------------------------------------------------------------------
CREATE TABLE modelcatalogcache (
    id          bigserial PRIMARY KEY,
    route_id    bigint NOT NULL,
    source_kind text NOT NULL DEFAULT '',
    models_source text NOT NULL DEFAULT '',
    raw_count   integer NOT NULL DEFAULT 0,
    usable_count integer NOT NULL DEFAULT 0,
    models_json jsonb NOT NULL DEFAULT '[]'::jsonb,
    fetched_at  timestamptz,
    expires_at  timestamptz,
    last_error  text NOT NULL DEFAULT '',
    CONSTRAINT uq_model_catalog_route_source UNIQUE (route_id, source_kind)
);

CREATE INDEX ix_modelcatalogcache_source_kind ON modelcatalogcache (source_kind);
CREATE INDEX ix_modelcatalogcache_expires_at ON modelcatalogcache (expires_at);
