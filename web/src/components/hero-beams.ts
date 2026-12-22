// Shared hero-beam geometry for the public heroes — a data-only module so
// HeroBeamBackdrop.tsx stays component-only (react-refresh).

export interface HeroBeam {
  d: string;
  dur: number;
  delay: number;
  w: number;
  c0: string;
  c1: string;
}

/** Full set — Landing hero. */
export const HERO_BEAMS_FULL: readonly HeroBeam[] = [
  { d: "M 0,120 Q 300,60 600,140 T 1200,120", dur: 10, delay: 0, w: 1.5, c0: "#3b82f6", c1: "#8b5cf6" },
  { d: "M 0,220 Q 250,160 500,240 T 1200,200", dur: 12, delay: 1.5, w: 1, c0: "#8b5cf6", c1: "#ec4899" },
  { d: "M 0,320 Q 350,260 700,340 T 1200,300", dur: 14, delay: 0.8, w: 1.5, c0: "#22d3ee", c1: "#3b82f6" },
  { d: "M 0,80 Q 400,20 800,100 T 1200,60", dur: 11, delay: 2, w: 2, c0: "#d8b4fe", c1: "#67e8f9" },
  { d: "M 0,160 Q 200,100 500,180 T 1200,140", dur: 15, delay: 1.2, w: 2, c0: "#f9a8d4", c1: "#c4b5fd" },
  { d: "M 0,280 Q 450,220 800,300 T 1200,260", dur: 13, delay: 0.5, w: 1, c0: "#60a5fa", c1: "#22c55e" },
];

/** Compact set — Pricing hero. */
export const HERO_BEAMS_COMPACT: readonly HeroBeam[] = [
  { d: "M 0,120 Q 300,60 600,140 T 1200,120", dur: 10, delay: 0, w: 1.5, c0: "#3b82f6", c1: "#8b5cf6" },
  { d: "M 0,220 Q 250,160 500,240 T 1200,200", dur: 12, delay: 1.5, w: 1, c0: "#8b5cf6", c1: "#ec4899" },
  { d: "M 0,320 Q 350,260 700,340 T 1200,300", dur: 14, delay: 0.8, w: 1.5, c0: "#22d3ee", c1: "#3b82f6" },
  { d: "M 0,80 Q 400,20 800,100 T 1200,60", dur: 11, delay: 2, w: 1, c0: "#a78bfa", c1: "#22d3ee" },
];
