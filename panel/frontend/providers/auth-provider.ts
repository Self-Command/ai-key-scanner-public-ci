import type { AuthProvider } from "@refinedev/core";

import { ApiError, api } from "@/lib/api";

export const authProvider: AuthProvider = {
  login: async ({ username, password }) => {
    try {
      await api.login(String(username), String(password));
      return { success: true, redirectTo: "/" };
    } catch (error) {
      return {
        success: false,
        error: {
          name: "LoginError",
          message: error instanceof Error ? error.message : "Login failed",
        },
      };
    }
  },
  logout: async () => {
    try {
      await api.logout();
    } catch {
      // The session may already be gone.
    }
    return { success: true, redirectTo: "/login" };
  },
  check: async () => {
    try {
      await api.me();
      return { authenticated: true };
    } catch {
      return { authenticated: false, redirectTo: "/login", logout: true };
    }
  },
  getIdentity: async () => {
    try {
      return await api.me();
    } catch {
      return null;
    }
  },
  getPermissions: async () => ["admin"],
  onError: async (error) => {
    if (error instanceof ApiError && error.status === 401) {
      return { logout: true, redirectTo: "/login" };
    }
    return { error };
  },
};
