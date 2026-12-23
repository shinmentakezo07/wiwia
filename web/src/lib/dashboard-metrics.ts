// Pure derivations for dashboard tiles: hourly sparkline series + prev-hour
// deltas. Kept free of React so they stay trivially testable.

import { percentile } from "./format";

export interface Delta {
  pct: number | null;
  dir: "up" | "down" | "flat";
}

function slotIndex(t: number, nowMin: number): number | null {
  const age = nowMin - Math.floor(t / 60); // 0 = current 5-min slot
  if (age < 0 || age >= 60) return null;
  return 11 - Math.floor(age / 5);
}

/** Sum `points` into twelve 5-minute buckets covering the last hour
 *  (oldest first). Points carry epoch-seconds; `nowMs` is injectable for tests. */
export function hourlySeries(
  points: Array<{ t: number; v: number }>,
  nowMs = Date.now(),
): number[] {
  const nowMin = Math.floor(nowMs / 60_000);
  const sums = new Array<number>(12).fill(0);
  for (const p of points) {
    const idx = slotIndex(p.t, nowMin);
    if (idx !== null) sums[idx] += p.v;
  }
  return sums;
}

/** Nearest-rank percentile per 5-minute bucket over the last hour (oldest
 *  first). Empty buckets are 0. Used for latency/TTFT sparklines, where
 *  summing values would turn traffic volume into a fake latency spike. */
export function hourlyPercentileSeries(
  points: Array<{ t: number; v: number }>,
  nowMs = Date.now(),
  q = 0.95,
): number[] {
  const nowMin = Math.floor(nowMs / 60_000);
  const buckets: number[][] = Array.from({ length: 12 }, () => []);
  for (const p of points) {
    const idx = slotIndex(p.t, nowMin);
    if (idx !== null) buckets[idx].push(p.v);
  }
  return buckets.map((vals) => percentile(vals, q));
}

/** Signed percent change vs the previous hour. Null when there is no previous
 *  value to compare against (rendered as a muted "—" chip, never ∞%). */
export function deltaVsPrevHour(current: number, previous: number): Delta {
  if (previous <= 0) return { pct: null, dir: "flat" };
  if (current === previous) return { pct: 0, dir: "flat" };
  const pct = ((current - previous) / previous) * 100;
  return { pct, dir: pct > 0 ? "up" : "down" };
}
