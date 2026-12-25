import type { SeasonMarkersDiagnostics } from "@/lib/api/libraries";
import { startSingleFlightPoll } from "@/lib/single-flight-poll";

export type ReadFollowedMarkerDiagnostics = (season: number | null) =>
  { request: Promise<SeasonMarkersDiagnostics> | null } | undefined;

/** Follows a submitted detection for one chapter session, independent of panel mount. */
export function createChapterMarkerDetection({
  season,
  load,
  current,
  settled,
}: {
  season: number | null;
  load: (signal: AbortSignal) => Promise<SeasonMarkersDiagnostics>;
  current: () => boolean;
  settled: () => void;
}) {
  const initial = new AbortController();
  let stopped = false;
  let stopPolling: (() => void) | undefined;
  let request: Promise<SeasonMarkersDiagnostics> | null = null;
  let acknowledgements = 0;
  const isCurrent = (signal: AbortSignal) => !stopped && !signal.aborted && current();

  async function read(signal: AbortSignal): Promise<boolean> {
    if (!isCurrent(signal)) return false;
    const observedAcknowledgements = acknowledgements;
    const pending = load(signal);
    request = pending;
    try {
      const diagnostics = await pending;
      if (!isCurrent(signal)) return false;
      // A read started before another acknowledgement cannot settle that submission.
      if (diagnostics.active !== false || observedAcknowledgements !== acknowledgements) return true;
      settled();
      return false;
    } catch {
      return isCurrent(signal);
    } finally {
      if (request === pending) request = null;
    }
  }

  return {
    season,
    get request() { return request; },
    acknowledge() { acknowledgements += 1; },
    start() {
      void read(initial.signal).then((again) => {
        if (again && isCurrent(initial.signal)) stopPolling = startSingleFlightPoll(read, 2000);
      });
    },
    stop() {
      stopped = true;
      initial.abort();
      stopPolling?.();
    },
  };
}
