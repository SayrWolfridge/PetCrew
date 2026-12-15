export interface OverviewInvalidation {
  version: number;
  generation: number;
}

export interface OverviewRefreshOptions<T> {
  listen: (listener: (event: OverviewInvalidation) => void) => Promise<() => void>;
  read: () => Promise<T>;
  accept: (value: T) => boolean;
  onSnapshot: (value: T) => void;
  onError: () => void;
  onLoading: (loading: boolean) => void;
}

export interface OverviewRefreshSession {
  refresh: () => void;
  dispose: () => void;
}

/** Subscribe before the first read; serialize event/manual reads and retain one dirty trailing read. */
export function startOverviewRefresh<T>(options: OverviewRefreshOptions<T>): OverviewRefreshSession {
  let disposed = false;
  let running = false;
  let dirty = false;
  let subscribed = false;
  let unlisten: (() => void) | undefined;

  const run = async () => {
    if (disposed) return;
    if (!subscribed) { dirty = true; return; }
    if (running) {
      dirty = true;
      return;
    }
    running = true;
    options.onLoading(true);
    try {
      do {
        dirty = false;
        try {
          const value = await options.read();
          if (!disposed) {
            if (options.accept(value)) options.onSnapshot(value);
            else options.onError();
          }
        } catch {
          if (!disposed) options.onError();
        }
      } while (dirty && !disposed);
    } finally {
      running = false;
      if (!disposed) options.onLoading(false);
    }
  };

  const dispose = () => {
    disposed = true;
    unlisten?.();
  };
  void (async () => {
    try {
      const stop = await options.listen((event) => {
        if (event.version === 1 && Number.isSafeInteger(event.generation) && event.generation >= 0) void run();
      });
      if (disposed) stop();
      else {
        unlisten = stop;
        subscribed = true;
        void run();
      }
    } catch {
      if (!disposed) {
        options.onError();
        subscribed = true;
        void run();
      }
    }
  })();
  return { refresh: () => { void run(); }, dispose };
}
