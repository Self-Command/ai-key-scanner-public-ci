import type { ProviderDefault } from "@/lib/types"

export function defaultManualEndpoint(
  mode: string,
  defaults: Partial<ProviderDefault> | undefined
): string {
  if (!defaults || mode === "all" || mode === "quota") return ""
  return defaults.models_list_url || defaults.models_url || ""
}

export function parseManualRoutes(value: string): string[] {
  return value
    .split(/[\n,]/)
    .map((route) => route.trim())
    .filter(Boolean)
}

export function manualEndpointError(value: string): string | null {
  const endpoint = value.trim()
  if (!endpoint) return null
  try {
    const url = new URL(endpoint)
    if (url.protocol === "http:" || url.protocol === "https:") return null
  } catch {
    // Fall through to the operator-facing message.
  }
  return "API 地址必须是以 http:// 或 https:// 开头的完整 URL；留空则使用厂商默认路由"
}
