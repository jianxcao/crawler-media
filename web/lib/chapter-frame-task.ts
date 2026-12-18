import { startSingleFlightPoll, type PollClock } from "./single-flight-poll.ts";

export type FrameState = "queued" | "running" | "completed" | "partial" | "failed" | "cancelled" | "superseded";
export interface FrameTask {
  task_id: string;
  generation: string;
  attempt: number;
  state: FrameState;
  total: number;
  ready: number;
  failed: number;
  targets: { index: number; ready: boolean; error: string | null }[];
}
export type FrameIdentity = Pick<FrameTask, "task_id" | "generation">;
export interface FrameStatus { task: FrameTask | null; empty: boolean; superseded?: boolean }
export function applyFrameStatus(current: FrameTask, incoming: FrameTask): FrameTask {
  return current.task_id !== incoming.task_id || current.generation !== incoming.generation || incoming.attempt < current.attempt ? current : incoming;
}
export function shouldPollFrameTask(task: FrameTask | null): boolean {
  return task?.state === "queued" || task?.state === "running";
}

export interface ChapterLoadOptions {
  storedOnly?: boolean;
}

export interface ChapterFrameOperation {
  signal: AbortSignal;
  current(): boolean;
  discover(loadOptions?: ChapterLoadOptions): Promise<void>;
}
interface SessionOptions<Chapter> {
  loadStatus(expected: FrameIdentity | undefined, signal: AbortSignal): Promise<FrameStatus>;
  loadChapters(signal: AbortSignal, loadOptions?: ChapterLoadOptions): Promise<Chapter[]>;
  onTask(task: FrameTask | null): void;
  onChapters(chapters: Chapter[]): void;
  onError(error: string | null): void;
  onBusy(busy: boolean): void;
  clock?: PollClock;
}

/** One selected file owns one session; every operation invalidates all old continuations. */
export function createChapterFrameSession<Chapter>(options: SessionOptions<Chapter>) {
  let epoch = 0;
  let stopped = false;
  let controller: AbortController | null = null;
  let stopPoll: (() => void) | undefined;
  let task: FrameTask | null = null;
  let defaultStoredOnly = false;
  type Write = { refresh?: ChapterLoadOptions; rediscover?: boolean };
  let activeWrite: Write | null = null;
  const invalidate = () => { epoch++; controller?.abort(); stopPoll?.(); stopPoll = undefined; };
  const begin = (initialLoadOptions: ChapterLoadOptions | undefined, write: Write | null) => {
    invalidate();
    const token = epoch;
    controller = new AbortController();
    const signal = controller.signal;
    const current = () => !stopped && token === epoch && !signal.aborted;
    let reloadPending = false;
    let activeLoadOptions = initialLoadOptions;
    const reload = async () => {
      if (!current()) return;
      if (write?.refresh) {
        if (write.refresh.storedOnly) activeLoadOptions = write.refresh;
        write.refresh = undefined;
      }
      reloadPending = true;
      try {
        const storedOnly = activeLoadOptions?.storedOnly ?? defaultStoredOnly;
        const effectiveOptions = storedOnly ? { storedOnly: true } : activeLoadOptions;
        const chapters = await options.loadChapters(signal, effectiveOptions);
        // A marker clear can arrive after this GET began. Discard the old
        // snapshot even if the queued storage-only read then needs a retry.
        if (!current() || write?.refresh) return;
        options.onChapters(chapters);
        options.onError(null);
        reloadPending = false;
      } catch {
        if (current() && !write?.refresh) options.onError("章节暂不可用");
      }
    };
    const accept = async (response: FrameStatus, explicit: boolean, reloadTerminal = true) => {
      if (!current()) return;
      if (explicit || response.superseded || !task) task = response.task;
      else if (response.task) task = applyFrameStatus(task, response.task);
      options.onTask(task);
      if (reloadTerminal || !reloadPending) options.onError(null);
      if (reloadTerminal && (response.superseded || !shouldPollFrameTask(task))) await reload();
    };
    const needsDiscovery = () => !!write?.rediscover && !shouldPollFrameTask(task);
    const rediscover = async () => {
      if (!write || !current() || !needsDiscovery()) return true;
      write.rediscover = false;
      try {
        const response = await options.loadStatus(undefined, signal);
        if (!current() || write.rediscover) return true;
        const next = response.task;
        const changed = next !== null && (
          next.task_id !== task?.task_id || next.generation !== task?.generation ||
          next.attempt !== task?.attempt || next.state !== task?.state
        );
        // Don't retry a failed chapter GET immediately just because the task
        // lookup succeeded. Its existing read-only retry remains scheduled.
        await accept(response, true, changed && !reloadPending);
        return true;
      } catch {
        if (current()) {
          write.rediscover = true;
          options.onError("状态暂不可用");
        }
        return false;
      }
    };
    const needsPoll = () => shouldPollFrameTask(task) || reloadPending || needsDiscovery();
    const follow = () => {
      if (!current() || !needsPoll()) return;
      stopPoll = startSingleFlightPoll(async (roundSignal) => {
        if (!current() || roundSignal.aborted) return false;
        if (needsDiscovery()) {
          await rediscover();
          return current() && !roundSignal.aborted && needsPoll();
        }
        if (reloadPending && !shouldPollFrameTask(task)) {
          await reload();
          return current() && !roundSignal.aborted && (reloadPending || shouldPollFrameTask(task));
        }
        if (!task) return false;
        const expected = { task_id: task.task_id, generation: task.generation };
        try {
          const response = await options.loadStatus(expected, signal);
          if (!current() || roundSignal.aborted) return false;
          // The identity-scoped status also reports a superseding task.
          if (write) write.rediscover = false;
          await accept(response, false);
          if (!current() || roundSignal.aborted) return false;
          if (reloadPending && shouldPollFrameTask(task) && !response.superseded) {
            await reload();
            if (!current() || roundSignal.aborted) return false;
          }
        } catch {
          if (!current() || roundSignal.aborted) return false;
          options.onError("状态暂不可用");
        }
        return needsPoll();
      }, 1000, options.clock);
    };
    const discover = async (loadOptions?: ChapterLoadOptions) => {
      if (loadOptions !== undefined) activeLoadOptions = loadOptions;
      await reload();
      if (!current()) return;
      try {
        const response = await options.loadStatus(undefined, signal);
        if (!current()) return;
        await accept(response, true);
        if (current() && !write) follow();
      } catch {
        if (!current()) return;
        options.onError("状态暂不可用");
        // Discovery also recovers without requiring a write or inventing a task.
        stopPoll = startSingleFlightPoll(async () => {
          if (!current()) return false;
          try {
            const response = await options.loadStatus(undefined, signal);
            if (!current()) return false;
            await accept(response, true);
            if (!current()) return false;
            follow();
            return false;
          } catch { return current(); }
        }, 1000, options.clock);
      }
    };
    return { signal, current, discover, accept, follow, reload, needsDiscovery, rediscover };
  };
  const runOperation = async (
    work: (operation: ReturnType<typeof begin>) => Promise<void>,
    loadOptions: ChapterLoadOptions | undefined,
    write: Write | null,
  ) => {
    if (stopped) return;
    activeWrite = write;
    const operation = begin(loadOptions, write);
    options.onBusy(true);
    options.onError(null);
    let failure: string | null = null;
    try { await work(operation); }
    catch (error) {
      failure = error instanceof Error ? error.message : "章节暂不可用";
    }
    // A notification that arrived during the last read still needs a fresh
    // snapshot. Finish it before polling, without submitting another write.
    while (operation.current() && write) {
      if (write.refresh) await operation.reload();
      else if (!operation.needsDiscovery() || !await operation.rediscover()) break;
    }
    if (!operation.current()) return;
    activeWrite = null;
    if (failure !== null) options.onError(failure);
    if (write && !stopPoll) operation.follow();
    options.onBusy(false);
  };
  return {
    run: (work: (operation: ChapterFrameOperation) => Promise<void>, loadOptions?: ChapterLoadOptions) =>
      runOperation(work, loadOptions, {}),
    discover: async (loadOptions?: ChapterLoadOptions) => {
      if (stopped) return;
      if (activeWrite) {
        // Background marker/probe updates must not abort a user POST. The
        // strictest read wins so a clear cannot republish a cloud answer.
        if (!activeWrite.refresh?.storedOnly) activeWrite.refresh = loadOptions ?? {};
        activeWrite.rediscover = true;
        return;
      }
      await runOperation((operation) => operation.discover(loadOptions), loadOptions, null);
    },
    generate: (load: (signal: AbortSignal) => Promise<FrameStatus>) => runOperation(async (operation) => {
      const response = await load(operation.signal);
      if (operation.current()) await operation.accept(response, true);
    }, undefined, {}),
    version: () => epoch,
    active: (version: number) => !stopped && epoch === version,
    setStoredOnly: (value: boolean) => { defaultStoredOnly = value; },
    stop: () => { stopped = true; activeWrite = null; invalidate(); },
  };
}
