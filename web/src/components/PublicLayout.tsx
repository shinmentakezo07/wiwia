// Public layout — top-nav + full footer for the unauthenticated front of the
// site (landing, models, docs, pricing, enterprise, etc.). Reuses the admin
// dark surface + ambient background tokens so the public pages share the same
// visual language as the console without pulling in the admin sidebar.

import { useRef } from "react";
import { Outlet, useLocation } from "react-router-dom";
import { Navbar } from "@/components/landing/Navbar";
import { PublicFooter } from "@/components/landing/Footer";
import { useScrollReveal } from "@/components/animated";

export function PublicLayout() {
  const location = useLocation();
  const contentRef = useRef<HTMLDivElement>(null);
  useScrollReveal(contentRef, location.pathname);

  return (
    <div data-admin className="relative z-0 min-h-screen bg-[var(--admin-bg)]">
      {/* Ambient background: faint grid + radial glows */}
      <div className="pointer-events-none fixed inset-0 overflow-hidden" style={{ zIndex: 0 }}>
        <div
          className="absolute inset-0 opacity-[0.02]"
          style={{
            backgroundImage: `
              linear-gradient(rgba(255,255,255,0.08) 1px, transparent 1px),
              linear-gradient(90deg, rgba(255,255,255,0.08) 1px, transparent 1px)
            `,
            backgroundSize: "64px 64px",
          }}
        />
        <div
          className="wiwi-ambient-glow absolute -left-40 -top-40 h-[600px] w-[600px] rounded-full"
          style={{ background: "radial-gradient(circle, rgba(59,130,246,0.04) 0%, transparent 60%)" }}
        />
        <div
          className="wiwi-ambient-glow-alt absolute -bottom-40 -right-40 h-[500px] w-[500px] rounded-full"
          style={{ background: "radial-gradient(circle, rgba(124,58,237,0.03) 0%, transparent 60%)" }}
        />
      </div>

      {/* Top nav */}
      <Navbar />

      {/* Content — keyed by pathname so a new route replays the entrance
          stagger and re-arms the scroll-reveal observer. */}
      <main className="admin-scroll relative z-10">
        <div
          ref={contentRef}
          key={location.pathname}
          className="admin-stagger mx-auto max-w-[1400px] p-4 sm:p-6 lg:p-8"
        >
          <Outlet />
        </div>
      </main>

      {/* Footer */}
      <PublicFooter />
    </div>
  );
}
