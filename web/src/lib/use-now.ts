// Live clock hook — re-renders every `interval` ms so relative "x ago"
// labels stay fresh. Split out of pages/logs-shared.tsx (components) so
// consumers that only want the clock don't pull log components in.

import { useEffect, useState } from "react";

export function useNow(interval = 15_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), interval);
    return () => clearInterval(id);
  }, [interval]);
  return now;
}
