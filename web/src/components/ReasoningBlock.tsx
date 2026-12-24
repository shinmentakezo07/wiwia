import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { ArrowDown, Check, ChevronDown, CircleStop, RefreshCw, Sparkles } from "lucide-react";
import { Button } from "./ui";

export type ReasoningPhase = "thinking" | "responding" | "complete" | "interrupted";

const PHASE_COPY: Record<ReasoningPhase, { label: string; detail: string; action: string }> = {
  thinking: { label: "Thinking…", detail: "Model is still reasoning", action: "Hide reasoning" },
  responding: { label: "Responding…", detail: "Writing the answer", action: "Show reasoning" },
  complete: { label: "Thought for a moment", detail: "Reasoning trace", action: "Show reasoning" },
  interrupted: { label: "Interrupted", detail: "Partial reasoning trace", action: "Show reasoning" },
};

/** The disclosure follows the stream until a person explicitly chooses a state. */
export function ReasoningBlock({
  text,
  phase,
  caret = false,
}: {
  text: string;
  phase: ReasoningPhase;
  caret?: boolean;
}) {
  const [open, setOpen] = useState(phase === "thinking");
  const userToggled = useRef(false);
  const regionRef = useRef<HTMLDivElement>(null);
  const followLatest = useRef(true);
  const [showJump, setShowJump] = useState(false);
  useEffect(() => {
    if (!userToggled.current) setOpen(phase === "thinking");
  }, [phase]);
  useLayoutEffect(() => {
    if (!open || !followLatest.current) return;
    const region = regionRef.current;
    if (!region) return;
    region.scrollTop = region.scrollHeight;
    setShowJump(false);
  }, [open, text, phase]);
  const copy = PHASE_COPY[phase];
  return (
    <details
      className="pg-reasoning mb-3"
      open={open}
      data-phase={phase}
      onToggle={(event) => {
        if (userToggled.current) setOpen(event.currentTarget.open);
      }}
    >
      <summary
        className="pg-reasoning-summary"
        onClick={() => {
          userToggled.current = true;
        }}
      >
        <span className="pg-reasoning-mark" aria-hidden>
          {phase === "thinking" ? <Sparkles size={15} /> : phase === "responding" ? <RefreshCw size={14} /> : phase === "interrupted" ? <CircleStop size={14} /> : <Check size={14} />}
        </span>
        <span className="pg-reasoning-heading">
          <span className="pg-reasoning-label">{copy.label}</span>
          <span className="pg-reasoning-status">{copy.detail}</span>
        </span>
        <span className="pg-reasoning-action">
          <span className="pg-reasoning-action-label">{open ? "Hide reasoning" : copy.action}</span>
          <ChevronDown size={15} className="pg-reasoning-chevron" aria-hidden />
        </span>
      </summary>
      <div className="pg-reasoning-body">
        <div
          ref={regionRef}
          className="pg-reasoning-scroll"
          role="region"
          aria-label="Model reasoning trace"
          tabIndex={0}
          onScroll={(event) => {
            const region = event.currentTarget;
            followLatest.current = region.scrollHeight - region.scrollTop - region.clientHeight <= 24;
            setShowJump(!followLatest.current);
          }}
        >
          <p className="pg-reasoning-text">
            {text}
            {caret && <span className="pg-caret" aria-hidden />}
          </p>
        </div>
        {showJump && (
          <div className="pg-reasoning-jump-wrap">
            <Button
              variant="ghost"
              className="pg-reasoning-jump"
              aria-label="Jump to latest reasoning"
              onClick={() => {
                followLatest.current = true;
                const region = regionRef.current;
                if (region) {
                  if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
                    region.scrollTop = region.scrollHeight;
                  } else {
                    region.scrollTo({ top: region.scrollHeight, behavior: "smooth" });
                  }
                }
                setShowJump(false);
              }}
            >
              <ArrowDown size={13} aria-hidden />
              Latest
            </Button>
          </div>
        )}
      </div>
    </details>
  );
}
