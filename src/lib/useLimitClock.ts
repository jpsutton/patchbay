import { useEffect, useState } from "react";
import type { CodeLive } from "./sessionLive";

/** Keep an offline host's last reported limit visible only until its reset. */
export function useLimitClock(live: Record<string, CodeLive>): number {
  const [tick, setTick] = useState(0);
  const now = Date.now();
  let next = Infinity;
  for (const row of Object.values(live)) {
    if (row.limited && row.limitedUntil != null && row.limitedUntil > now) {
      next = Math.min(next, row.limitedUntil);
    }
  }
  useEffect(() => {
    if (next === Infinity) return;
    const timer = window.setTimeout(() => setTick((n) => n + 1), Math.min(2_147_483_647, Math.max(0, next - Date.now())));
    return () => window.clearTimeout(timer);
  }, [next, tick]);
  return now;
}
