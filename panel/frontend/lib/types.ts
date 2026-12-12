export type Page<T> = {
  items: T[]
  total: number
  page: number
  page_size: number
}

export type ScanParams = {
  scan_mode: "head" | "full-history"
  // Kept as `string`: historical runs may still carry retired 0.3.0 values
  // (`auto` / `range-id` / `manual`), so narrowing to `"keyword"` would make
  // the read-only run detail page fail to compile (TS2367).
  discovery_mode: string
  max_repos: number
  since_days: number
  created_after: string
  created_before: string
  max_stars: number
  max_forks: number
  min_stars: number
  min_forks: number
  keyword_only: boolean
  queries?: string[]
  keyword_config?: Record<string, unknown> | null
  manual_only: boolean
  range_top_id: number
  range_cursor: number
  range_bottom_id: number
  range_id_batch: number
  range_id_workers: number
  range_boundary_guard: number
  range_direction: "asc" | "desc"
  range_catalog_db: string
  repos: string[]
  validate_findings?: boolean
  head_mode: "shallow" | "api"
  head_workers: number
  history_workers: number
  fetch_workers: number
  kingfisher_bin: string
  coverage_db: string
  skip_covered_head: boolean
  rescan_updated: boolean
  head_refresh: "off" | "on-push" | "always"
  history_refresh: "off" | "full" | "incremental"
  legacy_coverage: "trust" | "verify"
  coverage_strict_sha: boolean
  advanced_args: string[]
}

export type RunProgress = {
  max_repos?: number
  discovered?: number
  started?: number
  completed?: number
  failed?: number
  raw_candidates?: number
  fake_candidates?: number
  survivors?: number
  finding_events?: number
  validation_pending?: number
  validation_checking?: number
  validation_done?: number
  discovery_mode?: string
  range_key?: string
  range_top_id?: number
  range_bottom_id?: number
  range_next_id?: number
  range_high_watermark_id?: number
  range_pending?: number
  range_id_probes?: number
  range_public_hits?: number
  range_gaps_404?: number
  range_errors?: number
  range_candidates?: number
  range_filtered?: number
  range_stop_reason?: string
  valid?: number
  invalid?: number
  unverifiable?: number
  current_repo?: string
  discovery_stage?: string
  discovery_query?: string
  discovery_channel?: string
  discovery_queries?: number
  discovery_queries_run?: number
  discovery_requests?: number
  discovery_hits?: number
  discovery_gated?: number
  discovery_elapsed_s?: number
  last_duration_s?: number
  duration_s?: number
  finished?: boolean
  updated_at?: string
  mode?: string
}

export type Run = {
  id: string
  status: string
  params: ScanParams
  summary: {
    summary?: Record<string, unknown>
    coverage?: Record<string, unknown>
    keyword_engine?: Record<string, unknown>
  }
  progress?: RunProgress
  run_dir: string
  out_dir: string
  state_db: string
  pid: number | null
  exit_code: number | null
  error: string
  created_at: string
  started_at: string | null
  finished_at: string | null
  server_now?: string
  elapsed_s?: number
  deleted_at?: string | null
  files: string[]
}

export type RunEvent = {
  id: number
  seq: number
  event: string
  payload: Record<string, unknown>
  created_at: string
}

export type RunRepository = {
  repo: string
  repo_id: number | null
  web_url: string
  status: string
  stage: string
  source: string
  discovery_query: string
  created_at: string
  stars: number
  forks: number
  branch: string
  discovered_at: string
  started_at: string
  finished_at: string
  duration_s: number
  raw: number
  fake: number
  survivors: number
  unique: number
  scan_status?: string
  partial_reasons?: string[]
  error: string
  cleanup_error?: string
  retry_count?: number
  cleanup_ms?: number
  files_scanned?: number
  bytes_scanned?: number
  skip_reason: string
  cleanup_state: string
  last_event_seq: number
}

export type RunRepositoriesResponse = Page<RunRepository> & {
  last_seq: number
  last_event_id?: number
}

export type CredentialRoute = {
  id?: number
  preset_id?: string
  provider_id?: string
  region?: string
  plan?: string
  protocol?: string
  base_url?: string
  route_origin?: string
  auth_endpoint?: string
  models_endpoint?: string
  models_unauthenticated?: boolean
  supported?: boolean
}

export type Finding = {
  id: number
  run_id: string
  outcome?: string
  display_status?: string
  quota_display?: string
  quota_sort_value?: number
  quota_sort_unit?: string
  quota_sort_rank?: number
  run_status?: string
  repo: string
  platform?: string
  scheme?: string
  host?: string
  repo_id?: number | null
  repo_key?: string
  web_url?: string
  repo_source: string
  provider: string
  key_type: string
  status: string
  candidate_class?: string
  key_verdict?: string
  context_class?: string
  context_flags?: string[]
  candidate_reasons?: string[]
  filter_version?: string
  base_url_hint?: string
  route_hint?: string
  credential_id?: number | null
  credential_route_id?: number | null
  credential_route?: CredentialRoute | null
  verification_evidence?: {
    id?: number
    cache_key?: string
    method?: string
    endpoint?: string
    http_status?: number
    latency_ms?: number
    auth_status?: string
    capability_status?: string
    quota_status?: string
    attempts?: ValidationAttempt[]
    error?: string
    checked_at?: string
    expires_at?: string
  } | null
  reasons: string[]
  raw_key: string
  masked_key: string
  fingerprint: string
  occurrence_count?: number
  path: string
  line: number
  blob_oid: string
  source_ref?: string
  source_ref_kind?: string
  source_url?: string
  scope: string
  confidence: number
  match_reason: string
  discovery_query: string
  validation_status: string
  validation_method: string
  quota_status: string
  quota_kind?: string
  quota_summary?: string
  quota_raw: string
  quota_limit?: string
  quota_used?: string
  quota_remaining?: string
  validation_http_status?: number
  validation_endpoint?: string
  validation_error?: string
  validation_checked_at?: string
  repo_url?: string
  file_url?: string
  file_ref?: string
  validation?: FindingValidation | null
  state: string
  created_at: string
}

export type FindingValidation = {
  id?: number
  status?: string
  method?: string
  http_status?: number
  endpoint?: string
  latency_ms?: number
  quota_limit?: string
  quota_used?: string
  quota_remaining?: string
  quota_status?: string
  quota_kind?: string
  verdict_channel?: string
  verdict_proven?: boolean
  quota_summary?: string
  quota_raw?: string
  attempts?: ValidationAttempt[]
  error?: string
  checked_at?: string
}

export type ManualValidationResult = {
  status: string
  method: string
  http_status: number
  endpoint: string
  latency_ms: number
  quota_limit?: string | null
  quota_used?: string | null
  quota_remaining?: string | null
  quota_status: string
  quota_kind?: string
  quota_display?: string
  quota_raw: string
  error: string
  checked_at: string
  models?: string[]
  selected_model?: string
  failed_models?: string[]
  attempts?: ValidationAttempt[]
  raw_payload?: string
}

export type ValidationAttempt = {
  stage: string
  method: string
  url: string
  auth?: string
  model?: string
  page?: number
  http_status: number
  status_text?: string
  status: string
  latency_ms: number
  error: string
  response: string
}

export type ManualValidationResponse = {
  finding: Finding
  manual: ManualValidationResult
}

export type ProviderDefault = {
  name: string
  auth?: string
  models_url?: string
  models_list_url?: string
  quota_url?: string
  chat_url?: string
  responses_url?: string
  anthropic_url?: string
  gemini_url?: string
  decide_url?: string
  quota_kind?: string
  region?: string
  region_name?: string
  plan?: string
  no_list?: boolean
  quota_fields?: string[]
  supported?: boolean
  note?: string
}

export type BulkFindingsResponse = {
  updated: number
  skipped?: number
  items: {
    finding_id: number
    status?: string
    method?: string
    quota_status?: string
    http_status?: number
    endpoint?: string
    error?: string
    attempts?: ValidationAttempt[]
  }[]
}

export type Repository = {
  id: number
  repo_id: number | null
  full_name: string
  platform?: string
  scheme?: string
  host?: string
  repo_key?: string
  repo_url?: string
  clone_url?: string
  created_at: string
  first_seen_at: string
  stars: number
  forks: number
  fork: boolean
  source: string
  last_seen_run_id: string
  metadata: Record<string, unknown>
}

export type Keyword = {
  id: number
  run_id: string
  query: string
  score: number
  runs: number
  hits: number
  scans: number
  survivors: number
  validated: number
  valid: number
  high_value: number
  cooldown: number
  last_hit: string
  recent: number[]
}

export type KeywordSnapshotItem = {
  query: string
  score: number
  runs: number
  hits: number
  scans: number
  survivors: number
  validated: number
  valid: number
  high_value: number
  cooldown: number
  last_hit: string
  recent: number[]
  status: string
  source: string
}

export type KeywordSnapshot = {
  summary: Record<string, number | string | Array<Record<string, unknown>>>
  queries: KeywordSnapshotItem[]
  config: Record<string, unknown>
  cursor: number
  replenishment?: {
    generation: number
    rounds_used: number
    rounds_limit: number
    stalled_rounds: number
    terminal_reason: string
    window_generation?: number
    history: Array<Record<string, unknown>>
  }
}

export type KeywordCatalog = {
  hard_providers: string[]
  generic_terms: string[]
  query_suffixes: string[]
  filename_clusters: Record<string, string[]>
  compatibility_queries: string[]
  seed_queries: string[]
  seed_count: number
  default_config: Record<string, unknown>
}

export type KeywordConfig = {
  custom_queries: string[]
  custom_suffixes: string[]
  disabled_queries: string[]
  batch_size: number
  explore_ratio: number
  barren_rounds: number
  low_quality_rate: number
  cooldown_rounds: number
  auto_replenish: boolean
  replenish_rounds: number
  replenish_batch: number
  max_queries: number
  max_stalled_rounds: number
  context_mining: boolean
  window_widening: boolean
  widen_step_days: number
  max_since_days: number
  quality: Record<string, number>
}

export type KeywordLiveResponse = {
  run: {
    id: string
    status: string
    scan_mode: string
    keyword_only: boolean
    created_at: string
    progress?: RunProgress
  } | null
  snapshot: KeywordSnapshot | null
  catalog: KeywordCatalog
  config: KeywordConfig
  updated_at: string | null
}

export type Validation = {
  id: number
  run_id: string
  finding_id: number | null
  provider: string
  display_status?: string
  quota_display?: string
  quota_sort_rank?: number
  quota_sort_unit?: string
  quota_sort_value?: number
  verdict_channel?: string
  verdict_proven?: boolean
  fingerprint?: string
  occurrence_count?: number
  status: string
  method: string
  http_status: number
  endpoint: string
  latency_ms: number
  quota_limit: string
  quota_used: string
  quota_remaining: string
  quota_status: string
  quota_kind: string
  quota_summary?: string
  quota_raw: string
  attempts?: ValidationAttempt[]
  error: string
  checked_at: string
}

export type AuditEntry = {
  id: number
  action: string
  target: string
  ip: string
  user_agent: string
  payload: Record<string, unknown>
  created_at: string
}

export type DashboardSummary = {
  runs_total: number
  active_runs: number
  findings_total: number
  survivors: number
  valid: number
  repositories_total: number
  validations_total: number
  coverage: Record<string, unknown>
  by_provider: { name: string; count: number }[]
  by_status: { name: string; count: number }[]
}

export type Timeseries = { date: string; count: number }

export type CoverageData = {
  latest_run_id: string
  run_status?: string
  run_created_at?: string | null
  run_started_at?: string | null
  run_finished_at?: string | null
  run_error?: string
  params?: Record<string, unknown>
  progress?: RunProgress
  coverage: Record<string, unknown>
  source_health: Record<string, unknown>
  repositories_total: number
  by_source: { name: string; count: number }[]
  run_by_source?: { name: string; count: number }[]
}

export type CatalogOption = {
  value: string
  label: string
}

export type MetaCatalog = {
  providers: CatalogOption[]
  finding_statuses: CatalogOption[]
  finding_states: CatalogOption[]
  scopes: CatalogOption[]
  run_statuses: CatalogOption[]
  validation_statuses: CatalogOption[]
  quota_statuses: CatalogOption[]
  audit_actions: CatalogOption[]
}

export type SettingsData = {
  gitee_token_set: boolean
  gitee_token_masked: string
  default_max_repos: number
  default_scan_mode: "head" | "full-history"
  kingfisher_bin: string
  head_workers: number
  history_workers: number
  validate_findings: boolean
  validation_timeout: number
  manual_validation_timeout: number
  validation_concurrency: number
  validation_minimal: boolean
  effective_kingfisher_bin?: string
  kingfisher_bin_source?: string
  gitee_token_updated_at?: string | null
  updated_at?: string
}

export type ScheduleData = {
  enabled: boolean
  mode: "interval" | "daily"
  interval_minutes: number
  daily_time: string
  scan_params?: ScanParams
  scan_mode: "head" | "full-history"
  max_repos: number
  since_days: number
  max_stars: number
  max_forks: number
  min_stars: number
  min_forks: number
  keyword_only: boolean
  head_workers: number
  history_workers: number
  fetch_workers: number
  next_run_at: string | null
  last_run_at: string | null
  last_run_id: string | null
  last_error: string
  last_run?: Run | null
}

export type RevalidationData = {
  enabled: boolean
  interval_hours: number
  scope: "valid" | "quota_negative" | "all"
  budget_per_day: number
  concurrency: number
  timeout: number
  zero_interval_hours: number
  last_run_at: string | null
  last_error: string
}

export type SystemInfo = {
  version: string
  workspace: string
  db_path: string
  runs_dir: string
  reports_dir: string
  disk_free_bytes: number
  max_active_runs: number
  active_runs: number
}

export type Identity = {
  id: number
  username: string
  last_login_at: string | null
}
