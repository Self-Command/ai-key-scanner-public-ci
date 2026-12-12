import type {
  AuditEntry,
  BulkFindingsResponse,
  CoverageData,
  DashboardSummary,
  Finding,
  Identity,
  Keyword,
  KeywordCatalog,
  KeywordConfig,
  KeywordLiveResponse,
  MetaCatalog,
  ManualValidationResponse,
  Page,
  ProviderDefault,
  RevalidationData,
  Repository,
  Run,
  RunEvent,
  RunRepositoriesResponse,
  ScheduleData,
  ScanParams,
  SettingsData,
  SystemInfo,
  Timeseries,
  Validation,
} from "@/lib/types";

export class ApiError extends Error {
  status: number;
  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
  }
}

const errorMessages: Record<string, string> = {
  "authentication required": "请先登录",
  "invalid username or password": "用户名或密码错误",
  "too many login attempts": "登录尝试过于频繁，请稍后再试",
  "current password is incorrect": "当前密码不正确",
  "run not found": "扫描任务不存在",
  "finding not found": "命中记录不存在",
  "run is not active": "任务当前未运行",
  "run is still active": "任务仍在运行，请先停止",
  "run files are available after the run finishes": "任务完成后才能下载文件",
  "file not found": "文件不存在",
  "invalid path": "文件路径无效",
  "CSRF token missing or invalid": "安全令牌已失效，请刷新页面",
  "validation worker is offline": "验证工作进程离线，请稍后重试",
  "manual validation timed out": "手动验证超时，请稍后重试",
};

function extractDetail(detail: unknown, fallback: string): string {
  if (typeof detail === "string") {
    return errorMessages[detail] ?? detail;
  }
  if (Array.isArray(detail)) {
    const messages = detail
      .map((item) => {
        if (typeof item === "string") return item;
        if (item && typeof item === "object" && "msg" in item) {
          return String((item as { msg: unknown }).msg);
        }
        return "";
      })
      .filter(Boolean);
    if (messages.length) return messages.join("；");
  }
  if (detail && typeof detail === "object" && !Array.isArray(detail)) {
    const object = detail as { detail?: unknown; message?: unknown };
    if (typeof object.message === "string") {
      return errorMessages[object.message] ?? object.message;
    }
    if (typeof object.detail === "string") {
      return errorMessages[object.detail] ?? object.detail;
    }
  }
  return fallback;
}

function readCookie(name: string): string {
  if (typeof document === "undefined") return "";
  const prefix = `${name}=`;
  const item = document.cookie
    .split(";")
    .map((part) => part.trim())
    .find((part) => part.startsWith(prefix));
  return item ? decodeURIComponent(item.slice(prefix.length)) : "";
}

export async function apiFetch<T>(path: string, init: RequestInit = {}): Promise<T> {
  const method = (init.method ?? "GET").toUpperCase();
  const headers = new Headers(init.headers);
  if (!["GET", "HEAD", "OPTIONS"].includes(method)) {
    let csrfToken = readCookie("panel_csrf");
    if (!csrfToken) {
      try {
        csrfToken = await ensureCsrf();
      } catch {
        // Let the write request surface the API's authentication error.
      }
    }
    if (csrfToken) headers.set("X-CSRF-Token", csrfToken);
  }
  if (init.body && !headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }
  const response = await fetch(path, {
    ...init,
    headers,
    credentials: "include",
    cache: "no-store",
  });
  if (!response.ok) {
    const body = await response.json().catch(() => ({ detail: response.statusText }));
    throw new ApiError(response.status, extractDetail(body.detail, "请求失败"));
  }
  return (await response.json()) as T;
}

export async function ensureCsrf(): Promise<string> {
  const existing = readCookie("panel_csrf");
  if (existing) return existing;
  const response = await apiFetch<{ csrf_token: string }>("/api/auth/csrf");
  return response.csrf_token;
}

export async function downloadRawFindings(
  params: Record<string, string | number | boolean | undefined> = {},
) {
  const url = `/api/findings/export${queryString({ ...params, masked: "false" })}`;
  const response = await fetch(url, {
    credentials: "include",
    headers: { "X-CSRF-Token": readCookie("panel_csrf") },
  });
  if (!response.ok) {
    const body = await response.json().catch(() => ({ detail: response.statusText }));
    throw new ApiError(response.status, extractDetail(body.detail, "导出失败"));
  }
  const blob = await response.blob();
  const objectUrl = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = objectUrl;
  link.download = "findings-raw.csv";
  link.click();
  URL.revokeObjectURL(objectUrl);
}

function queryString(params: Record<string, string | number | boolean | undefined>): string {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value === undefined || value === "") continue;
    search.set(key, String(value));
  }
  const text = search.toString();
  return text ? `?${text}` : "";
}

export const api = {
  me: () => apiFetch<Identity>("/api/auth/me"),
  login: async (username: string, password: string) => {
    await ensureCsrf();
    return apiFetch<Identity & { csrf_token: string }>("/api/auth/login", {
      method: "POST",
      body: JSON.stringify({ username, password }),
    });
  },
  logout: () => apiFetch<{ ok: boolean }>("/api/auth/logout", { method: "POST" }),
  changePassword: (current_password: string, new_password: string) =>
    apiFetch<{ ok: boolean }>("/api/auth/password", {
      method: "POST",
      body: JSON.stringify({ current_password, new_password }),
    }),
  dashboard: () => apiFetch<DashboardSummary>("/api/dashboard/summary"),
  timeseries: (days = 14) =>
    apiFetch<{ items: Timeseries[] }>(`/api/dashboard/timeseries?days=${days}`),
  runs: (params: Record<string, string | number | undefined> = {}) =>
    apiFetch<Page<Run>>(`/api/runs${queryString(params)}`),
  run: (id: string) => apiFetch<Run>(`/api/runs/${id}`),
  startRun: (payload: ScanParams) =>
    apiFetch<Run>("/api/runs", { method: "POST", body: JSON.stringify(payload) }),
  stopRun: (id: string) => apiFetch<Run>(`/api/runs/${id}/stop`, { method: "POST" }),
  retryRun: (id: string) => apiFetch<Run>(`/api/runs/${id}/retry`, { method: "POST" }),
  deleteRun: (id: string) => apiFetch<{ ok: boolean }>(`/api/runs/${id}`, { method: "DELETE" }),
  runEvents: (id: string, afterId = 0) =>
    apiFetch<{ items: RunEvent[] }>(`/api/runs/${id}/events?after_id=${afterId}`),
  runRepositories: (
    id: string,
    params: Record<string, string | number | undefined> = {},
  ) =>
    apiFetch<RunRepositoriesResponse>(
      `/api/runs/${encodeURIComponent(id)}/repositories${queryString(params)}`,
    ),
  findings: (params: Record<string, string | number | boolean | undefined> = {}) =>
    apiFetch<Page<Finding>>(`/api/findings${queryString(params)}`),
  finding: (id: number) => apiFetch<Finding>(`/api/findings/${id}`),
  manualValidateFinding: (
    id: number,
    payload: {
      mode: string;
      endpoint?: string;
      api_key?: string;
      headers?: Record<string, string>;
      routes?: string[];
    },
    options?: { signal?: AbortSignal },
  ) =>
    apiFetch<ManualValidationResponse>(`/api/findings/${id}/validate`, {
      method: "POST",
      body: JSON.stringify(payload),
      signal: options?.signal,
    }),
  bulkFindings: (payload: {
    ids: number[];
    action: "set_state" | "revalidate";
    state?: string;
    mode?: string;
    endpoint?: string;
    headers?: Record<string, string>;
    routes?: string[];
  }) =>
    apiFetch<BulkFindingsResponse>("/api/findings/bulk", {
      method: "POST",
      body: JSON.stringify(payload),
    }),
  revealFinding: (id: number) =>
    apiFetch<{ raw_key: string; line_text: string }>(`/api/findings/${id}/reveal`, {
      method: "POST",
    }),
  setFindingState: (id: number, state: string) =>
    apiFetch<Finding>(`/api/findings/${id}/state`, {
      method: "PUT",
      body: JSON.stringify({ state }),
    }),
  findingsExportUrl: (params: Record<string, string | number | boolean | undefined> = {}) =>
    `/api/findings/export${queryString(params)}`,
  downloadRawFindings,
  repositories: (params: Record<string, string | number | undefined> = {}) =>
    apiFetch<Page<Repository>>(`/api/repositories${queryString(params)}`),
  coverage: (runId = "") =>
    apiFetch<CoverageData>(`/api/coverage${queryString({ run_id: runId })}`),
  keywords: (params: Record<string, string | number | undefined> = {}) =>
    apiFetch<Page<Keyword>>(`/api/keywords${queryString(params)}`),
  keywordCatalog: () =>
    apiFetch<{ catalog: KeywordCatalog; config: KeywordConfig }>(
      "/api/keywords/catalog",
    ),
  keywordConfig: () => apiFetch<KeywordConfig>("/api/keywords/config"),
  updateKeywordConfig: (
    payload: KeywordConfig & { apply_to_run_id?: string },
  ) =>
    apiFetch<KeywordConfig>("/api/keywords/config", {
      method: "PUT",
      body: JSON.stringify(payload),
    }),
  keywordLive: (runId = "") =>
    apiFetch<KeywordLiveResponse>(
      `/api/keywords/live${queryString({ run_id: runId })}`,
    ),
  validations: (params: Record<string, string | number | undefined> = {}) =>
    apiFetch<Page<Validation>>(`/api/validations${queryString(params)}`),
  settings: () => apiFetch<SettingsData>("/api/settings"),
  schedule: () => apiFetch<ScheduleData>("/api/schedule"),
  updateSchedule: (payload: Record<string, unknown>) =>
    apiFetch<ScheduleData>("/api/schedule", {
      method: "PUT",
      body: JSON.stringify(payload),
    }),
  runScheduleNow: () =>
    apiFetch<{ ok: boolean; run: Run | null; schedule: ScheduleData }>(
      "/api/schedule/run-now",
      { method: "POST" },
    ),
  revalidation: () => apiFetch<RevalidationData>("/api/revalidation"),
  updateRevalidation: (payload: Record<string, unknown>) =>
    apiFetch<RevalidationData>("/api/revalidation", {
      method: "PUT",
      body: JSON.stringify(payload),
    }),
  updateSettings: (payload: Record<string, unknown>) =>
    apiFetch<SettingsData>("/api/settings", {
      method: "PUT",
      body: JSON.stringify(payload),
    }),
  audit: (params: Record<string, string | number | undefined> = {}) =>
    apiFetch<Page<AuditEntry>>(`/api/audit${queryString(params)}`),
  catalog: () => apiFetch<MetaCatalog>("/api/meta/catalog"),
  providers: () =>
    apiFetch<{ providers: Record<string, ProviderDefault> }>(
      "/api/meta/providers",
    ),
  systemInfo: () => apiFetch<SystemInfo>("/api/meta/system"),
};
