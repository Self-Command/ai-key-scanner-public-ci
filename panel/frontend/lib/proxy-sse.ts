import type { NextRequest } from "next/server";

export async function proxySse(request: NextRequest, path: string) {
  const upstream = process.env.API_PROXY_URL ?? "http://127.0.0.1:8000";
  const response = await fetch(`${upstream}${path}`, {
    method: "GET",
    headers: {
      accept: "text/event-stream",
      cookie: request.headers.get("cookie") ?? "",
      "last-event-id": request.headers.get("last-event-id") ?? "",
    },
    cache: "no-store",
  });

  if (!response.ok || !response.body) {
    return new Response(response.body, {
      status: response.status,
      headers: {
        "Content-Type": response.headers.get("content-type") ?? "text/plain",
      },
    });
  }

  return new Response(response.body, {
    status: 200,
    headers: {
      "Content-Type": "text/event-stream; charset=utf-8",
      "Cache-Control": "no-cache, no-transform",
      Connection: "keep-alive",
      "X-Accel-Buffering": "no",
    },
  });
}
