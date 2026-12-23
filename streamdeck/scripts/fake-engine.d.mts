export interface FakeEngine {
  port: number;
  state: { problems: unknown[]; refuse: boolean; liveSince: number | null; program: string; [k: string]: unknown };
  dispatch(method: string, params?: unknown): unknown;
  emit(event: string, data: unknown): void;
  setData(key: string, value: unknown): void;
  pause(): void;
  resume(): void;
  kick(): void;
  setPluginRunning(id: string, running: boolean): void;
  bet(user: string, side: "yes" | "no", amount: number): boolean;
  close(): Promise<void>;
}
export function startFakeEngine(opts?: { port?: number; token?: string; statusEveryMs?: number; scenes?: { id: string; name: string }[]; tokens?: Record<string, string[]> }): Promise<FakeEngine>;
