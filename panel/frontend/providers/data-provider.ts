import type { DataProvider } from "@refinedev/core";

import { apiFetch } from "@/lib/api";

function pageParams(pagination?: { current?: number; pageSize?: number }) {
  return {
    page: pagination?.current ?? 1,
    page_size: pagination?.pageSize ?? 50,
  };
}

function filterParams(filters?: { field?: string; value?: unknown }[]) {
  const result: Record<string, string> = {};
  for (const filter of filters ?? []) {
    if (!filter.field || filter.value === undefined || filter.value === "") continue;
    result[String(filter.field)] = Array.isArray(filter.value)
      ? String(filter.value[0] ?? "")
      : String(filter.value);
  }
  return result;
}

export const dataProvider: DataProvider = {
  getList: async ({ resource, pagination, filters }) => {
    const params = new URLSearchParams({
      ...Object.fromEntries(
        Object.entries(pageParams(pagination)).map(([key, value]) => [key, String(value)]),
      ),
      ...filterParams(filters as { field?: string; value?: unknown }[]),
    });
    const response = await apiFetch<{ items: unknown[]; total: number }>(
      `/api/${resource}?${params.toString()}`,
    );
    return { data: response.items as never[], total: response.total };
  },
  getOne: async ({ resource, id }) => {
    const data = await apiFetch(`/api/${resource}/${id}`);
    return { data: data as never };
  },
  create: async ({ resource, variables }) => {
    const data = await apiFetch(`/api/${resource}`, {
      method: "POST",
      body: JSON.stringify(variables),
    });
    return { data: data as never };
  },
  update: async ({ resource, id, variables }) => {
    const data = await apiFetch(`/api/${resource}/${id}`, {
      method: "PUT",
      body: JSON.stringify(variables),
    });
    return { data: data as never };
  },
  deleteOne: async ({ resource, id }) => {
    await apiFetch(`/api/${resource}/${id}`, { method: "DELETE" });
    return { data: { id } as never };
  },
  getApiUrl: () => "/api",
};
