// Motion hooks for the console: a reduced-motion probe and a number that
// eases towards its target instead of snapping. Kept in its own module (hooks
// only) because both the UI kit (stat tiles via AnimatedNumber) and
// console-visuals.tsx (gauges, meters) depend on it — a shared leaf avoids an
// import cycle between them.

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { RefObject } from "react";

/** True when the OS asks for reduced motion OR the console setting is on. */
export function useReducedMotion(): boolean {
  const [reduced, setReduced] = useState(() => {
    if (typeof window === "undefined") return false;
    return (
      window.matchMedia("(prefers-reduced-motion: reduce)").matches ||
      document.documentElement.classList.contains("reduce-motion")
    );
  });
  useEffect(() => {
    const mq = window.matchMedia("(prefers-reduced-motion: reduce)");
    const update = () =>
      setReduced(
        mq.matches || document.documentElement.classList.contains("reduce-motion"),
      );
    const obs = new MutationObserver(update);
    obs.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["class"],
    });
    mq.addEventListener("change", update);
    return () => {
      obs.disconnect();
      mq.removeEventListener("change", update);
    };
  }, []);
  return reduced;
}

/** Ease `value` towards its new target so counters tick instead of jumping. */
export function useAnimatedNumber(value: number, ms = 650): number {
  const reduced = useReducedMotion();
  const [shown, setShown] = useState(value);
  const shownRef = useRef(value);
  const rafRef = useRef<number | null>(null);

  useEffect(() => {
    shownRef.current = shown;
  }, [shown]);

  useEffect(() => {
    const from = shownRef.current;
    if (from === value) return;
    if (reduced || ms <= 0) {
      setShown(value);
      return;
    }
    const t0 = performance.now();
    const step = (now: number) => {
      const p = Math.min(1, (now - t0) / ms);
      const eased = 1 - Math.pow(1 - p, 3);
      setShown(from + (value - from) * eased);
      if (p < 1) rafRef.current = requestAnimationFrame(step);
    };
    rafRef.current = requestAnimationFrame(step);
    return () => {
      if (rafRef.current !== null) cancelAnimationFrame(rafRef.current);
    };
  }, [value, ms, reduced]);

  return shown;
}

/**
 * Reveal `.scroll-reveal` descendants once they enter the viewport.
 *
 * The container only receives `.scroll-reveal-ready` (which hides its targets)
 * after the observer is installed, so a page with JavaScript disabled or a
 * reader who prefers reduced motion still sees every section. Each target is
 * revealed once and unobserved. `routeKey` re-arms the observer when the layout
 * swaps in a new page.
 */
export function useScrollReveal(
  rootRef: RefObject<HTMLElement | null>,
  routeKey: string,
): void {
  const reduced = useReducedMotion();

  // Layout effect: hide the targets before first paint so they do not flash
  // visible, then fade in when the observer reports them on screen.
  useLayoutEffect(() => {
    const root = rootRef.current;
    if (!root || reduced || typeof IntersectionObserver === "undefined") return;
    const io = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (!entry.isIntersecting) continue;
          entry.target.classList.add("is-revealed");
          io.unobserve(entry.target);
        }
      },
      { rootMargin: "0px 0px -6% 0px", threshold: 0 },
    );
    root.classList.add("scroll-reveal-ready");
    const observe = (el: Element) => {
      if (el instanceof HTMLElement && el.matches(".scroll-reveal:not(.is-revealed)")) {
        io.observe(el);
      }
      for (const child of el.querySelectorAll(".scroll-reveal:not(.is-revealed)")) {
        io.observe(child);
      }
    };
    for (const el of root.querySelectorAll(".scroll-reveal:not(.is-revealed)")) io.observe(el);
    // Sections that arrive with async data (or after a filter change) are not
    // present on the first pass — watch for them so they never stay hidden.
    const mo = new MutationObserver((records) => {
      for (const record of records) {
        for (const node of record.addedNodes) {
          if (node.nodeType === Node.ELEMENT_NODE) observe(node as Element);
        }
      }
    });
    mo.observe(root, { childList: true, subtree: true });
    return () => {
      mo.disconnect();
      io.disconnect();
      root.classList.remove("scroll-reveal-ready");
    };
  }, [rootRef, reduced, routeKey]);
}
