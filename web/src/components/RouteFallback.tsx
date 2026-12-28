/** Suspense fallback for lazily-loaded routes — a branded loading beam instead
 *  of an empty frame while the next page's chunk downloads. Lives outside the
 *  `[data-admin]` token scope, so it uses literal palette values. */
export function RouteFallback() {
  return (
    <div
      role="status"
      aria-live="polite"
      aria-label="Loading page"
      className="flex min-h-[60vh] flex-col items-center justify-center gap-4 px-6"
    >
      <div
        aria-hidden
        className="relative h-1 w-44 overflow-hidden rounded-full bg-white/[0.07]"
      >
        <span className="wiwi-route-loader absolute inset-y-0 left-0 w-1/2 rounded-full" />
      </div>
      <span className="font-mono text-[10px] uppercase tracking-[0.2em] text-zinc-500">
        Loading
      </span>
    </div>
  );
}
