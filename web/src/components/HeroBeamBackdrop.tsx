// Shared hero backdrop — animated gradient beams drifting across a hero
// section. Extracted from the identical local copies in Landing.tsx and
// Pricing.tsx so every public hero uses the same motion language. Beam
// geometry lives in ./hero-beams so this file stays component-only
// (react-refresh).

import { useId } from "react";
import { useReducedMotion } from "@/components/animated";
import { HERO_BEAMS_FULL } from "@/components/hero-beams";
import type { HeroBeam } from "@/components/hero-beams";

export function HeroBeamBackdrop(props: {
  beams?: readonly HeroBeam[];
  className?: string;
}) {
  const id = useId().replace(/[:]/g, "");
  const beams = props.beams ?? HERO_BEAMS_FULL;
  const reducedMotion = useReducedMotion();
  return (
    <svg
      className={`pointer-events-none absolute inset-0 h-full w-full ${props.className ?? "opacity-70"}`}
      viewBox="0 0 1200 400"
      preserveAspectRatio="xMidYMid slice"
      aria-hidden
    >
      <defs>
        {beams.map((b, i) => (
          <linearGradient
            key={i}
            id={`hb-${id}-${i}`}
            gradientUnits="userSpaceOnUse"
            x1="0"
            y1="0"
            x2="1200"
            y2="0"
            gradientTransform={
              reducedMotion ? undefined : `translate(${-120 - (960 * b.delay) / b.dur} 0)`
            }
          >
            <stop offset="0.3" stopColor={b.c0} stopOpacity="0" />
            <stop offset="0.4" stopColor={b.c0} stopOpacity={reducedMotion ? 0.65 : 1} />
            <stop offset="0.6" stopColor={b.c1} />
            <stop offset="1" stopColor={b.c1} stopOpacity="0" />
            {/* Translate the complete gradient rather than each stop, so SVG
                never reorders or clamps animated offsets. */}
            {!reducedMotion && (
              <animateTransform
                attributeName="gradientTransform"
                type="translate"
                values="0 0;1680 0"
                dur={`${b.dur}s`}
                begin={`${b.delay}s`}
                repeatCount="indefinite"
              />
            )}
          </linearGradient>
        ))}
      </defs>
      {beams.map((b, i) => (
        <g key={i}>
          <path d={b.d} fill="none" stroke="rgba(255,255,255,0.03)" strokeWidth={b.w} />
          <path
            d={b.d}
            fill="none"
            stroke={`url(#hb-${id}-${i})`}
            strokeWidth={b.w}
            strokeLinecap="round"
            strokeDasharray={reducedMotion ? "110 2000" : undefined}
          />
        </g>
      ))}
    </svg>
  );
}
