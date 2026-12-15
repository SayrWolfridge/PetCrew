import { describe, expect, it, vi } from "vitest";
import { startOverviewRefresh } from "./project-overview-refresh";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

describe("project overview invalidation refresh", () => {
  it("subscribes before the initial read and coalesces bursts during a read into one trailing read", async () => {
    const first = deferred<string>();
    const order: string[] = [];
    let notify!: (event: { version: number; generation: number }) => void;
    const unlisten = vi.fn<() => void>();
    const read = vi.fn().mockImplementationOnce(() => { order.push("read"); return first.promise; })
      .mockImplementation(async () => { order.push("read"); return "fresh"; });
    const session = startOverviewRefresh({
      listen: async (listener) => { order.push("listen"); notify = listener; return unlisten; },
      read,
      accept: () => true,
      onSnapshot: vi.fn(), onError: vi.fn(), onLoading: vi.fn(),
    });
    await vi.waitFor(() => expect(order).toEqual(["listen", "read"]));
    notify({ version: 2, generation: 1 });
    notify({ version: 1, generation: -1 });
    expect(read).toHaveBeenCalledTimes(1);
    notify({ version: 1, generation: 1 });
    notify({ version: 1, generation: 2 });
    notify({ version: 1, generation: 3 });
    session.refresh();
    first.resolve("initial");
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(2));
    expect(read).toHaveBeenCalledTimes(2);
    session.dispose();
  });

  it("keeps the last good snapshot on read or schema failure and ignores events after disposal", async () => {
    const read = vi.fn().mockResolvedValueOnce("good").mockResolvedValueOnce("bad schema").mockRejectedValueOnce(new Error("offline"));
    const onSnapshot = vi.fn();
    const onError = vi.fn();
    let notify!: (event: { version: number; generation: number }) => void;
    const unlisten = vi.fn();
    const session = startOverviewRefresh({
      listen: async (listener) => { notify = listener; return unlisten; }, read,
      accept: (value) => value === "good", onSnapshot, onError, onLoading: vi.fn(),
    });
    await vi.waitFor(() => expect(onSnapshot).toHaveBeenCalledWith("good"));
    notify({ version: 1, generation: 4 });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
    notify({ version: 1, generation: 5 });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledTimes(2));
    session.dispose();
    expect(unlisten).toHaveBeenCalledOnce();
    notify({ version: 1, generation: 6 });
    expect(read).toHaveBeenCalledTimes(3);
  });

  it("disposes a listener that resolves after unmount and does not start the initial read", async () => {
    const listening = deferred<() => void>();
    const read = vi.fn();
    const unlisten = vi.fn();
    const session = startOverviewRefresh({
      listen: async () => listening.promise, read, accept: () => true,
      onSnapshot: vi.fn(), onError: vi.fn(), onLoading: vi.fn(),
    });
    session.dispose();
    listening.resolve(unlisten);
    await vi.waitFor(() => expect(unlisten).toHaveBeenCalledOnce());
    expect(unlisten).toHaveBeenCalledOnce();
    expect(read).not.toHaveBeenCalled();
  });

  it("falls back to initial and manual reads when event subscription fails", async () => {
    const read = vi.fn().mockResolvedValue("fresh");
    const onSnapshot = vi.fn();
    const onError = vi.fn();
    const session = startOverviewRefresh({
      listen: async () => { throw new Error("listener unavailable"); }, read,
      accept: () => true, onSnapshot, onError, onLoading: vi.fn(),
    });
    await vi.waitFor(() => expect(onSnapshot).toHaveBeenCalledWith("fresh"));
    session.refresh();
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(2));
    expect(onError).toHaveBeenCalledOnce();
    session.dispose();
  });

  it("does not commit a read that resolves after unmount", async () => {
    const pending = deferred<string>();
    const read = vi.fn(() => pending.promise);
    const onSnapshot = vi.fn();
    const session = startOverviewRefresh({
      listen: async () => () => {}, read, accept: () => true,
      onSnapshot, onError: vi.fn(), onLoading: vi.fn(),
    });
    await vi.waitFor(() => expect(read).toHaveBeenCalledOnce());
    session.dispose();
    pending.resolve("late");
    await Promise.resolve();
    expect(onSnapshot).not.toHaveBeenCalled();
  });
});
