export type SelectOption = {
  value: string
  label: string
}

export const providerLabels: Record<string, string> = {
  openai: "OpenAI",
  anthropic: "Anthropic",
  openrouter: "OpenRouter",
  huggingface: "Hugging Face",
  groq: "Groq",
  xai: "xAI",
  fireworks: "Fireworks",
  replicate: "Replicate",
  deepseek: "DeepSeek",
  mistral: "Mistral",
  cohere: "Cohere",
  together: "Together AI",
  cerebras: "Cerebras",
  google_ai: "Google AI",
  voyage: "Voyage AI",
  stability: "Stability AI",
  elevenlabs: "ElevenLabs",
  moonshot: "月之暗面",
  siliconflow: "硅基流动",
  zhipu: "智谱 AI",
  zai: "Z.ai",
  minimax: "MiniMax",
  dashscope: "阿里云百炼",
  perplexity: "Perplexity",
  volcengine_ark: "火山方舟",
  fal: "fal.ai",
  azure_openai: "Azure OpenAI",
  aws_bedrock: "AWS Bedrock",
  mineru: "MinerU",
  custom: "自定义厂商",
  unknown: "未知厂商",
}

export const providerOptions: SelectOption[] = Object.entries(providerLabels)
  .filter(([value]) => !["custom", "unknown"].includes(value))
  .map(([value, label]) => ({ value, label }))
  .sort((a, b) => a.label.localeCompare(b.label, "zh-CN"))

export const findingStatusLabels: Record<string, string> = {
  UNVERIFIED: "待验证",
  PLACEHOLDER: "占位符",
  INVALID_FORMAT: "格式无效",
  LIKELY_FAKE: "疑似假 Key",
  LOW_CONFIDENCE: "低置信度",
  CANARY: "金丝雀样本",
}

export const findingStatusOptions: SelectOption[] = Object.entries(
  findingStatusLabels
).map(([value, label]) => ({ value, label }))

export const findingOutcomeLabels: Record<string, string> = {
  fake: "假 Key",
  pending: "待验证",
  checking: "验证中",
  valid: "有效",
  valid_no_quota: "有效（无可用额度）",
  limited: "有效（受限）",
  invalid: "无效",
  unverifiable: "无法验证",
}

export const findingOutcomeOptions: SelectOption[] = Object.entries(
  findingOutcomeLabels
).map(([value, label]) => ({ value, label }))

export const findingStateLabels: Record<string, string> = {
  new: "待处理",
  handled: "已处理",
  ignored: "已忽略",
  false_positive: "误报",
}

export const findingStateOptions: SelectOption[] = Object.entries(
  findingStateLabels
).map(([value, label]) => ({ value, label }))

export const scopeLabels: Record<string, string> = {
  head: "当前版本",
  history: "历史提交",
}

export const scopeOptions: SelectOption[] = Object.entries(scopeLabels).map(
  ([value, label]) => ({ value, label })
)

export const runStatusLabels: Record<string, string> = {
  queued: "排队中",
  running: "运行中",
  stopping: "停止中",
  completed: "已完成",
  partial: "部分完成",
  failed: "失败",
  stopped: "已停止",
  deleted: "已删除",
}

export const runStatusOptions: SelectOption[] = Object.entries(
  runStatusLabels
).map(([value, label]) => ({ value, label }))

export const scanModeLabels: Record<string, string> = {
  head: "仅当前版本",
  "full-history": "完整历史",
}

// Kept for historical run display: 0.3.0 runs may still carry the retired
// `auto` / `range-id` / `manual` discovery values.
export const discoveryModeLabels: Record<string, string> = {
  auto: "自动发现",
  keyword: "关键词引擎",
  "range-id": "范围顺序扫描",
  manual: "只扫手工仓库",
}

export const scanModeOptions: SelectOption[] = Object.entries(
  scanModeLabels
).map(([value, label]) => ({ value, label }))

export const validationStatusLabels: Record<string, string> = {
  VALID: "有效",
  VALID_NO_QUOTA: "有效（额度耗尽）",
  VALID_LIMITED: "有效（受限）",
  INVALID: "无效",
  FORBIDDEN: "无权限",
  RATE_LIMITED: "被限流",
  CHECKING: "验证中",
  PENDING: "待验证",
  INCOMPLETE_CREDENTIAL: "凭据不完整",
  NO_ENDPOINT: "无可验证接口",
  NO_SECRET: "缺少多字段凭据",
  NO_KEY: "无 Key",
  UNKNOWN: "未知",
  UNKNOWN_PROVIDER: "未知厂商",
}

export const validationStatusOptions: SelectOption[] = Object.entries(
  validationStatusLabels
).map(([value, label]) => ({ value, label }))

export const quotaStatusLabels: Record<string, string> = {
  QUOTA_HAS: "额度已获取",
  QUOTA_OK: "额度查询成功",
  QUOTA_ZERO: "无可用额度",
  QUOTA_EXHAUSTED: "额度已耗尽",
  QUOTA_NOT_APPLICABLE: "无额度接口",
  QUOTA_NOT_RETURNED: "未返回额度",
  QUOTA_QUERY_FAILED: "额度查询失败",
  QUOTA_ERROR: "额度查询失败",
  QUOTA_NOT_CHECKED: "额度未检查",
  NO_QUOTA_ENDPOINT: "无额度接口",
  NO_ENDPOINT: "无可验证接口",
}

export const quotaKindLabels: Record<string, string> = {
  balance: "余额",
  plan: "计划额度",
  usage: "用量",
  quota: "额度",
}

export const validationMethodLabels: Record<string, string> = {
  models: "模型列表",
  quota: "额度接口",
  minimal_request: "最小请求",
  manual_auto: "手动 · 自动",
  manual_quota: "手动 · 额度",
  manual_models: "手动 · 自动模型验证",
  manual_minimal: "旧版手动 · 最小请求",
  none: "未验证",
}

export const repositorySourceLabels: Record<string, string> = {
  keyword: "关键词",
  owner: "用户 / 组织",
  user: "用户",
  prefix: "用户前缀",
  user_prefix: "用户前缀",
  user_prefix_owner: "前缀用户仓库",
  widget: "搜索索引",
  repo_id: "仓库 ID",
  "range-id": "范围顺序扫描",
  manual: "手工指定",
  seed: "种子仓库",
  unknown: "未知来源",
}

export const repositoryStatusLabels: Record<string, string> = {
  discovered: "已发现",
  queued: "排队中",
  scanning: "扫描中",
  done: "已完成",
  failed: "失败",
  skipped: "已跳过",
}

export const repositoryStageLabels: Record<string, string> = {
  discovered: "已发现",
  queued: "排队",
  scanning: "扫描",
  readme: "README",
  files: "文件枚举",
  head: "HEAD",
  history: "完整历史",
  retry: "等待重试",
  rate_limit_wait: "限流等待",
  skipped: "已跳过",
  partial: "部分扫描",
  done: "扫描完成",
  failed: "扫描失败",
  cleanup: "缓存清理",
}

export const cleanupStateLabels: Record<string, string> = {
  done: "已清理",
  pending: "待清理",
  failed: "清理失败 / 可能残留",
}

export const auditActionLabels: Record<string, string> = {
  login: "登录成功",
  "login.failed": "登录失败",
  logout: "退出登录",
  "password.change": "修改密码",
  "settings.update": "更新设置",
  "run.start": "启动扫描",
  "run.stop": "停止扫描",
  "run.delete": "删除任务",
  "finding.reveal": "查看原始 Key",
  "finding.state": "更新命中状态",
  "finding.export": "导出命中结果",
  "finding.manual_validate": "手动验证 Key",
  "finding.bulk_validate": "批量验证 Key",
  "finding.bulk_state": "批量更新处置",
  "keyword.config": "更新关键词配置",
  "schedule.update": "更新定时扫描",
  "schedule.run": "手动触发定时扫描",
  "revalidation.update": "更新 Key 复验计划",
}

export const eventLabels: Record<string, string> = {
  pipeline_start: "流水线启动",
  discovery_progress: "发现进度",
  discovery_done: "发现完成",
  range_default_seed: "范围扫描默认种子",
  range_pending: "重放范围候选",
  range_batch: "范围批次",
  range_batch_error: "范围批次失败",
  range_done: "范围扫描结束",
  repo_discovered: "发现仓库",
  repo_queued: "仓库进入扫描队列",
  repo_scan_start: "开始扫描仓库",
  repo_scan_done: "仓库扫描完成",
  repo_retry: "仓库扫描重试",
  rate_limit_wait: "Gitee 限流等待",
  repo_skipped: "仓库跳过",
  repo_cleanup_done: "仓库缓存已清理",
  repo_cleanup_failed: "仓库缓存清理失败",
  finding: "发现 Key",
  pipeline_done: "流水线完成",
  discovery_error: "发现错误",
}

export const artifactLabels: Record<string, string> = {
  "report.json": "完整报告",
  "report.md": "报告摘要",
  "candidates.csv": "候选明细",
  "validation.json": "验证结果",
  "events.jsonl": "实时事件",
}

export function labelOf(
  labels: Record<string, string>,
  value: string | null | undefined
): string {
  if (!value) return "—"
  return labels[value] ?? value
}

export function shortId(value: string, length = 10): string {
  return value.length > length ? value.slice(0, length) : value
}

const dateTimeFormatter = new Intl.DateTimeFormat("zh-CN", {
  year: "numeric",
  month: "2-digit",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
})

const dateFormatter = new Intl.DateTimeFormat("zh-CN", {
  year: "numeric",
  month: "2-digit",
  day: "2-digit",
})

export function formatDateTime(value: string | null | undefined): string {
  if (!value) return "—"
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? value : dateTimeFormatter.format(date)
}

export function formatDate(value: string | null | undefined): string {
  if (!value) return "—"
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? value : dateFormatter.format(date)
}

export function formatDuration(
  startedAt: string | null | undefined,
  finishedAt: string | null | undefined
): string {
  if (!startedAt) return "—"
  const start = new Date(startedAt).getTime()
  const end = finishedAt ? new Date(finishedAt).getTime() : Date.now()
  if (Number.isNaN(start) || Number.isNaN(end) || end < start) return "—"
  return formatElapsedSeconds((end - start) / 1000)
}

export function formatElapsedSeconds(value: number): string {
  const seconds = Math.max(0, Math.round(value))
  if (seconds < 60) return `${seconds} 秒`
  const minutes = Math.floor(seconds / 60)
  const rest = seconds % 60
  if (minutes < 60) return `${minutes} 分 ${rest} 秒`
  return `${Math.floor(minutes / 60)} 小时 ${minutes % 60} 分`
}

export function formatPercent(value: number): string {
  return `${(value * 100).toFixed(1)}%`
}

export function displayJsonValue(value: string | null | undefined): string {
  if (!value || value === "null") return "—"
  try {
    const parsed = JSON.parse(value)
    if (parsed === null || parsed === undefined) return "—"
    return typeof parsed === "object"
      ? JSON.stringify(parsed, null, 2)
      : String(parsed)
  } catch {
    return value
  }
}

export function objectEntries(value: unknown): [string, unknown][] {
  if (!value || typeof value !== "object" || Array.isArray(value)) return []
  return Object.entries(value as Record<string, unknown>)
}

export function displayValue(value: unknown): string {
  if (value === null || value === undefined || value === "") return "—"
  if (typeof value === "boolean") return value ? "是" : "否"
  if (typeof value === "object") return JSON.stringify(value, null, 2)
  return String(value)
}
