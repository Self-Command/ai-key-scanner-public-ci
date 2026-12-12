"use client";

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
} from "react";

export type RealtimeEvent = {
  topic: string;
  data: Record<string, unknown>;
  ts: number;
};

type RealtimeStatus = "connecting" | "connected" | "reconnecting";
type Handler = (event: RealtimeEvent) => void;

type RealtimeContextValue = {
  status: RealtimeStatus;
  subscribe: (topic: string, handler: Handler) => () => void;
};

const RealtimeContext = createContext<RealtimeContextValue | null>(null);

export function RealtimeProvider({ children }: { children: React.ReactNode }) {
  const [status, setStatus] = useState<RealtimeStatus>("connecting");
  const listeners = useRef(new Map<string, Set<Handler>>());

  useEffect(() => {
    const source = new EventSource("/api/events/stream");
    source.onopen = () => setStatus("connected");
    source.onerror = () => setStatus("reconnecting");
    source.onmessage = (message) => {
      try {
        const payload = JSON.parse(message.data) as RealtimeEvent;
        const handlers = listeners.current.get(payload.topic);
        handlers?.forEach((handler) => handler(payload));
        const wildcard = listeners.current.get("*");
        wildcard?.forEach((handler) => handler(payload));
      } catch {
        // Ignore malformed events; the stream reconnects independently.
      }
    };
    return () => source.close();
  }, []);

  const subscribe = useCallback((topic: string, handler: Handler) => {
    const handlers = listeners.current.get(topic) ?? new Set<Handler>();
    handlers.add(handler);
    listeners.current.set(topic, handlers);
    return () => {
      handlers.delete(handler);
      if (!handlers.size) listeners.current.delete(topic);
    };
  }, []);

  return (
    <RealtimeContext.Provider value={{ status, subscribe }}>
      {children}
    </RealtimeContext.Provider>
  );
}

export function useRealtime() {
  const context = useContext(RealtimeContext);
  if (!context) {
    throw new Error("useRealtime must be used within RealtimeProvider");
  }
  return context;
}

export function useRealtimeRefresh(
  topics: string[],
  callback: (event: RealtimeEvent) => void,
  debounceMs = 50,
) {
  const { subscribe } = useRealtime();
  const callbackRef = useRef(callback);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    callbackRef.current = callback;
  }, [callback]);

  const topicKey = topics.join("|");
  useEffect(() => {
    const unsubscribers = topicKey.split("|").filter(Boolean).map((topic) =>
      subscribe(topic, (event) => {
        if (timerRef.current) clearTimeout(timerRef.current);
        timerRef.current = setTimeout(() => callbackRef.current(event), debounceMs);
      }),
    );
    return () => {
      unsubscribers.forEach((unsubscribe) => unsubscribe());
      if (timerRef.current) clearTimeout(timerRef.current);
    };
  }, [debounceMs, subscribe, topicKey]);
}
