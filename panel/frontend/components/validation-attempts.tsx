import type { ValidationAttempt } from "@/lib/types";

import { Badge } from "@/components/ui/badge";

const stageLabels: Record<string, string> = {
  quota: "额度",
  models: "模型列表",
  model_probe: "模型探测",
};

export function ValidationAttempts({
  attempts,
  defaultOpen = false,
}: {
  attempts?: ValidationAttempt[];
  defaultOpen?: boolean;
}) {
  if (!attempts?.length) return null;
  return (
    <details
      className="rounded-lg border bg-muted/20 p-3"
      open={defaultOpen}
    >
      <summary className="cursor-pointer text-xs font-medium text-muted-foreground">
        HTTP 请求明细（{attempts.length}）
      </summary>
      <div className="mt-3 space-y-3">
        {attempts.map((attempt, index) => (
          <div
            key={`${attempt.stage}-${attempt.url}-${attempt.model}-${index}`}
            className="rounded-lg border bg-background p-3"
          >
            <div className="flex flex-wrap items-center gap-2">
              <Badge variant="outline">
                {stageLabels[attempt.stage] ?? attempt.stage}
              </Badge>
              <Badge variant="outline">{attempt.method}</Badge>
              <span className="font-mono text-xs">
                HTTP {attempt.http_status || "—"}
                {attempt.status_text ? ` ${attempt.status_text}` : ""}
              </span>
              <span className="text-xs text-muted-foreground">
                {attempt.latency_ms} ms · {attempt.status}
              </span>
              {attempt.auth ? (
                <span className="text-xs text-muted-foreground">
                  auth={attempt.auth}
                </span>
              ) : null}
              {attempt.page ? (
                <span className="text-xs text-muted-foreground">
                  page={attempt.page}
                </span>
              ) : null}
              {attempt.model ? (
                <span className="font-mono text-xs">{attempt.model}</span>
              ) : null}
            </div>
            <div className="mt-2 break-all font-mono text-[11px] text-muted-foreground">
              {attempt.url}
            </div>
            {attempt.error ? (
              <pre className="mt-2 max-h-32 overflow-auto whitespace-pre-wrap rounded bg-rose-500/5 p-2 text-xs text-rose-700 dark:text-rose-300">
                {attempt.error}
              </pre>
            ) : null}
            {attempt.response ? (
              <details className="mt-2">
                <summary className="cursor-pointer text-xs text-muted-foreground">
                  响应体
                </summary>
                <pre className="mt-1 max-h-48 overflow-auto whitespace-pre-wrap rounded bg-muted p-2 text-xs">
                  {attempt.response}
                </pre>
              </details>
            ) : null}
          </div>
        ))}
      </div>
    </details>
  );
}
