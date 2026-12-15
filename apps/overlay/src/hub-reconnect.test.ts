import { beforeEach, afterEach, describe, expect, it, vi } from "vitest";
import { getHubSnapshot, subscribeToHub } from "./hub";
import type { HubConnection, HubSnapshot } from "./types";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const oldConnection: HubConnection = {
  endpoint: "http://127.0.0.1:49746",
  token: "old-token",
  protocol_version: "1.0",
};
const newConnection: HubConnection = {
  endpoint: "http://127.0.0.1:53718",
  token: "new-token",
  protocol_version: "1.0",
};

function snapshot(revision: number): HubSnapshot {
  return { revision, agents: [], overflow: 0 };
}

async function flushMicrotasks() {
  for (let index = 0; index < 12; index += 1) await Promise.resolve();
}

function healthyStream(signal: AbortSignal) {
  return new ReadableStream<Uint8Array>({
    start(controller) {
      signal.addEventListener(
        "abort",
        () => controller.error(new DOMException("aborted", "AbortError")),
        { once: true },
      );
    },
  });
}

describe("Monitor hub reconnect", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.stubGlobal("window", globalThis);
    invoke.mockReset();
    vi.stubGlobal("fetch", vi.fn());
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("resolves the current endpoint after stream loss and starts from its latest snapshot", async () => {
    invoke.mockResolvedValueOnce(oldConnection).mockResolvedValueOnce(newConnection);
    const streamRequests: string[] = [];
    const fetchMock = vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = String(input);
      if (url.endsWith("/v1/snapshot")) {
        return { ok: true, json: async () => snapshot(url.includes("49746") ? 41 : 4) } as Response;
      }
      streamRequests.push(url);
      if (url.includes("49746")) throw new TypeError("old Core endpoint closed");
      return {
        ok: true,
        body: healthyStream(init?.signal as AbortSignal),
      } as Response;
    });
    const connections: HubConnection[] = [];
    const snapshots: HubSnapshot[] = [];
    const statuses: string[] = [];
    const stop = subscribeToHub(
      (connection) => connections.push(connection),
      (next) => snapshots.push(next),
      (status) => statuses.push(status),
    );

    await flushMicrotasks();
    expect(streamRequests).toEqual([
      "http://127.0.0.1:49746/v1/snapshots/stream?after=41",
    ]);
    await vi.advanceTimersByTimeAsync(1000);
    await flushMicrotasks();

    expect(connections).toEqual([oldConnection, newConnection]);
    expect(snapshots.map(({ revision }) => revision)).toEqual([41, 4]);
    expect(streamRequests).toEqual([
      "http://127.0.0.1:49746/v1/snapshots/stream?after=41",
      "http://127.0.0.1:53718/v1/snapshots/stream?after=4",
    ]);
    expect(fetchMock).toHaveBeenCalledWith(
      "http://127.0.0.1:53718/v1/snapshots/stream?after=4",
      expect.objectContaining({
        headers: { Authorization: "Bearer new-token" },
        signal: expect.any(AbortSignal),
      }),
    );
    expect(statuses).toContain("online");

    stop();
    await flushMicrotasks();
    await vi.advanceTimersByTimeAsync(1000);
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(streamRequests).toHaveLength(2);
  });

  it("retries a failed startup lookup and can be disposed while waiting", async () => {
    invoke.mockRejectedValueOnce(new Error("Core descriptor unavailable"))
      .mockResolvedValueOnce(newConnection);
    vi.mocked(fetch).mockResolvedValueOnce({
      ok: true,
      json: async () => snapshot(7),
    } as Response).mockImplementationOnce(async (_input, init) => ({
      ok: true,
      body: healthyStream(init?.signal as AbortSignal),
    } as Response));
    const snapshots: HubSnapshot[] = [];
    const stop = subscribeToHub(() => {}, (next) => snapshots.push(next), () => {});

    await flushMicrotasks();
    expect(invoke).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1000);
    await flushMicrotasks();

    expect(invoke).toHaveBeenCalledTimes(2);
    expect(snapshots.map(({ revision }) => revision)).toEqual([7]);
    stop();
    await flushMicrotasks();
    await vi.advanceTimersByTimeAsync(1000);
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  it("aborts a pending snapshot request when the watcher is disposed", async () => {
    invoke.mockResolvedValueOnce(newConnection);
    let snapshotSignal: AbortSignal | undefined;
    vi.mocked(fetch).mockImplementationOnce((_input, init) => {
      snapshotSignal = init?.signal as AbortSignal;
      return new Promise((_resolve, reject) => {
        snapshotSignal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")), {
          once: true,
        });
      });
    });
    const stop = subscribeToHub(() => {}, () => {}, () => {});

    await flushMicrotasks();
    expect(snapshotSignal?.aborted).toBe(false);
    stop();
    await flushMicrotasks();

    expect(snapshotSignal?.aborted).toBe(true);
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it("bounds a hung snapshot request and aborts its fetch", async () => {
    let requestSignal: AbortSignal | undefined;
    vi.mocked(fetch).mockImplementationOnce((_input, init) => {
      requestSignal = init?.signal as AbortSignal;
      return new Promise((_resolve, reject) => {
        requestSignal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")), {
          once: true,
        });
      });
    });
    const request = getHubSnapshot(newConnection);
    const requestFailure = request.catch((error: unknown) => error);
    await flushMicrotasks();

    await vi.advanceTimersByTimeAsync(5000);
    expect(await requestFailure).toMatchObject({ message: "hub_snapshot_timeout" });
    expect(requestSignal?.aborted).toBe(true);
  });

  it("cancels a malformed old stream before opening the replacement stream", async () => {
    invoke.mockResolvedValueOnce(oldConnection).mockResolvedValueOnce(newConnection);
    const order: string[] = [];
    let replacementOpenedAfterCancel = false;
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = String(input);
      if (url.endsWith("/v1/snapshot")) {
        return { ok: true, json: async () => snapshot(url.includes("49746") ? 22 : 3) } as Response;
      }
      if (url.includes("49746")) {
        const malformed = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(new TextEncoder().encode("event: snapshot\ndata: malformed-json\n\n"));
          },
          cancel() {
            order.push("old stream cancelled");
          },
        });
        return { ok: true, body: malformed } as Response;
      }
      replacementOpenedAfterCancel = order.includes("old stream cancelled");
      return { ok: true, body: healthyStream(init?.signal as AbortSignal) } as Response;
    });
    const stop = subscribeToHub(() => {}, () => {}, () => {});

    await flushMicrotasks();
    expect(order).toEqual(["old stream cancelled"]);
    await vi.advanceTimersByTimeAsync(1000);
    await flushMicrotasks();

    expect(replacementOpenedAfterCancel).toBe(true);
    expect(invoke).toHaveBeenCalledTimes(2);
    stop();
    await flushMicrotasks();
  });

  it("does not retry when disposed during the reconnect delay", async () => {
    invoke.mockRejectedValueOnce(new Error("descriptor unavailable"));
    const stop = subscribeToHub(() => {}, () => {}, () => {});

    await flushMicrotasks();
    expect(invoke).toHaveBeenCalledTimes(1);
    stop();
    await vi.advanceTimersByTimeAsync(1000);
    await flushMicrotasks();

    expect(invoke).toHaveBeenCalledTimes(1);
  });
});
