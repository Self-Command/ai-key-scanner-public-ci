"use client";

import { Refine } from "@refinedev/core";
import routerProvider from "@refinedev/nextjs-router";
import type { PropsWithChildren } from "react";

import { authProvider } from "@/providers/auth-provider";
import { dataProvider } from "@/providers/data-provider";
import { notificationProvider } from "@/providers/notification-provider";

export function RefineContext({ children }: PropsWithChildren) {
  return (
    <Refine
      routerProvider={routerProvider}
      dataProvider={dataProvider}
      authProvider={authProvider}
      notificationProvider={notificationProvider}
      resources={[
        { name: "runs", list: "/runs", show: "/runs/:id" },
        { name: "findings", list: "/findings" },
        { name: "repositories", list: "/repositories" },
        { name: "keywords", list: "/keywords" },
        { name: "validations", list: "/validations" },
        { name: "audit", list: "/audit" },
      ]}
      options={{
        syncWithLocation: true,
        warnWhenUnsavedChanges: true,
      }}
    >
      {children}
    </Refine>
  );
}
