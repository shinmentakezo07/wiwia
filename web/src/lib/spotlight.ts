import type { PointerEvent } from "react";

type SpotlightElement = HTMLElement & {
  _spotlightRaf?: number;
  _spotX?: number;
  _spotY?: number;
};

/**
 * Track the pointer inside an element so a CSS spotlight can follow it.
 *
 * Writes `--x` / `--y` in the element's own coordinate space, coalesced to at
 * most one write per animation frame. Attach directly as `onPointerMove` to
 * any element whose CSS reads those variables (`.admin-card-spot`,
 * `.ent-spotlight`, `.wiwi-plan::before`, …).
 */
export function trackSpotlight(e: PointerEvent<HTMLElement>): void {
  const el = e.currentTarget as SpotlightElement;
  el._spotX = e.clientX;
  el._spotY = e.clientY;
  if (el._spotlightRaf !== undefined) return;
  el._spotlightRaf = requestAnimationFrame(() => {
    el._spotlightRaf = undefined;
    const r = el.getBoundingClientRect();
    el.style.setProperty("--x", `${(el._spotX ?? 0) - r.left}px`);
    el.style.setProperty("--y", `${(el._spotY ?? 0) - r.top}px`);
  });
}
