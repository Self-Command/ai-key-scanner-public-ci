import type { NextRequest } from "next/server";

import { proxySse } from "@/lib/proxy-sse";

export const dynamic = "force-dynamic";
export const runtime = "nodejs";

export async function GET(request: NextRequest) {
  return proxySse(request, "/api/events/stream");
}
