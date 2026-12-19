// At most one timer, including after a long hidden period. A manual reload
// supersedes the pending schedule. Its caller controls cancellation of the I/O.
export function pollWhileVisible<T>(
  load: (manual: boolean) => Promise<T>,
  interval: number | (() => number),
  signal: AbortSignal,
  options: { delayed?: boolean; repeat?: (result: T) => boolean } = {},
) {
  const delayMs = typeof interval === 'number' ? () => interval : interval;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let due: number | undefined = Date.now() + (options.delayed ? delayMs() : 0);
  let generation = 0;

  const run = async (manual: boolean) => {
    clearTimeout(timer);
    due = undefined;
    const current = ++generation;
    const result = await load(manual);
    if (!signal.aborted && generation === current && (options.repeat?.(result) ?? true)) {
      due = Date.now() + delayMs();
      schedule();
    }
    return result;
  };

  const schedule = () => {
    clearTimeout(timer);
    if (document.hidden || due === undefined || signal.aborted) return;
    const delay = due - Date.now();
    if (delay <= 0) void run(false);
    else timer = setTimeout(schedule, delay);
  };

  document.addEventListener('visibilitychange', schedule, { signal });
  signal.addEventListener('abort', () => clearTimeout(timer), { once: true });
  schedule();
  return () => run(true);
}
