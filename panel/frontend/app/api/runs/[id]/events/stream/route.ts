import type { NextRequest } from "next/server";

import { proxySse } from "@/lib/proxy-sse";

export const dynamic = "force-dynamic";
export const runtime = "nodejs";

export async function GET(
  request: NextRequest,
  context: { params: Promise<{ id: string }> },
) {
  const { id } = await context.params;
  return proxySse(
    request,
    `/api/runs/${encodeURIComponent(id)}/events/stream${request.nextUrl.search}`,
  );
}
