const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;

/**
 * Wait before the next refresh of a view that is still empty.
 * The first minute keeps `baseMs`. Each later window is half as frequent:
 * 1–5 min, 5–10 min, 10 min–1 hr, then 1–10 hr. After 10 hours, once an hour.
 */
export function pollDelay(elapsedMs: number, baseMs: number): number {
  const elapsed = Math.max(0, elapsedMs);
  if (elapsed < MINUTE_MS) {
    return baseMs;
  }
  if (elapsed < 5 * MINUTE_MS) {
    return baseMs * 2;
  }
  if (elapsed < 10 * MINUTE_MS) {
    return baseMs * 4;
  }
  if (elapsed < HOUR_MS) {
    return baseMs * 8;
  }
  if (elapsed < 10 * HOUR_MS) {
    return baseMs * 16;
  }
  return HOUR_MS;
}
