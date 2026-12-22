// Console stats helpers — the pure data math behind the console visuals
// (components/console-visuals.tsx renders the results; this module holds the
// derivations so pages can build profiles without pulling components in).

export interface LatencyProfile {
  buckets: { label: string; count: number }[];
  p50: number;
  p95: number;
  max: number;
  samples: number;
}

const DEFAULT_LATENCY_EDGES = [50, 100, 250, 500, 1000, 2000, 4000];

/** Build a LatencyProfile from raw millisecond samples. */
export function latencyProfile(
  values: number[],
  edges: number[] = DEFAULT_LATENCY_EDGES,
): LatencyProfile {
  const clean = values.filter((v) => v > 0).sort((a, b) => a - b);
  const labels: string[] = [];
  const bounds: Array<[number, number]> = [];
  let lo = 0;
  for (const hi of edges) {
    labels.push(hi >= 1000 ? `${hi / 1000}k` : String(hi));
    bounds.push([lo, hi]);
    lo = hi;
  }
  labels.push(`${edges[edges.length - 1] / 1000}k+`);
  bounds.push([lo, Number.POSITIVE_INFINITY]);

  const buckets = labels.map((label, i) => ({
    label,
    count: clean.filter((v) => v >= bounds[i][0] && v < bounds[i][1]).length,
  }));
  const at = (q: number) =>
    clean.length ? clean[Math.min(clean.length - 1, Math.floor(clean.length * q))] : 0;
  return {
    buckets,
    p50: at(0.5),
    p95: at(0.95),
    max: clean.length ? clean[clean.length - 1] : 0,
    samples: clean.length,
  };
}

// -- status mix --------------------------------------------------------------

export interface StatusSlice {
  label: string;
  count: number;
  color: string;
}

/** Standard 2xx/4xx/5xx grouping for a list of HTTP statuses. */
export function statusSlices(statuses: number[]): StatusSlice[] {
  const buckets: StatusSlice[] = [
    { label: "2xx success", count: 0, color: "#34d399" },
    { label: "4xx client error", count: 0, color: "#fbbf24" },
    { label: "5xx upstream error", count: 0, color: "#f87171" },
  ];
  for (const s of statuses) {
    if (s >= 500) buckets[2].count += 1;
    else if (s >= 400) buckets[1].count += 1;
    else buckets[0].count += 1;
  }
  return buckets;
}
