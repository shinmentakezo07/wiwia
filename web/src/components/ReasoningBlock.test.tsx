// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { ReasoningBlock } from "./ReasoningBlock";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });

function draw(root: Root, props: Parameters<typeof ReasoningBlock>[0]): void {
  act(() => root.render(<ReasoningBlock {...props} />));
}

describe("ReasoningBlock", () => {
  it("opens during thinking with an explicit live phase and a disclosure affordance", () => {
    const html = renderToStaticMarkup(<ReasoningBlock text="Compare the choices." phase="thinking" />);
    expect(html).toContain("open=\"\"");
    expect(html).toContain("Thinking…");
    expect(html).toContain("Model is still reasoning");
    expect(html).toContain("Hide reasoning");
    expect(html).toContain('aria-label="Model reasoning trace"');
  });

  it("closes when the answer arrives and identifies the new response phase", () => {
    const html = renderToStaticMarkup(<ReasoningBlock text="Compare the choices." phase="responding" />);
    expect(html).not.toContain("open=\"\"");
    expect(html).toContain("Responding…");
    expect(html).toContain("Writing the answer");
    expect(html).toContain("Show reasoning");
  });

  it("does not present a stopped trace as complete", () => {
    const html = renderToStaticMarkup(<ReasoningBlock text="Partial analysis." phase="interrupted" />);
    expect(html).toContain("Interrupted");
    expect(html).toContain('data-phase="interrupted"');
  });

  it("uses a quiet completed label rather than a live activity status", () => {
    const html = renderToStaticMarkup(<ReasoningBlock text="Compare the choices." phase="complete" />);
    expect(html).toContain("Thought for a moment");
    expect(html).not.toContain("Responding…");
  });

  it("lets the reader review earlier lines without dragging them back down on new deltas", async () => {
    const host = document.createElement("div");
    document.body.append(host);
    const root: Root = createRoot(host);
    draw(root, { text: "Line one\nLine two\nLine three", phase: "thinking" });
    let region = host.querySelector<HTMLElement>('[aria-label="Model reasoning trace"]')!;
    Object.defineProperties(region, { clientHeight: { value: 80 }, scrollHeight: { value: 240, configurable: true } });
    window.matchMedia = vi.fn().mockReturnValue({ matches: true });
    region.scrollTop = 40;
    act(() => region.dispatchEvent(new Event("scroll")));

    draw(root, { text: "Line one\nLine two\nLine three\nLine four", phase: "thinking" });
    expect(region.scrollTop).toBe(40);
    const jump = host.querySelector<HTMLButtonElement>('[aria-label="Jump to latest reasoning"]')!;

    act(() => jump.click());
    region = host.querySelector<HTMLElement>('[aria-label="Model reasoning trace"]')!;
    expect(region.scrollTop).toBe(region.scrollHeight);
    region.scrollTop = 40;
    Object.defineProperty(region, "scrollHeight", { value: 300 });
    draw(root, { text: "Line one\nLine two\nLine three\nLine four\nLine five", phase: "thinking" });
    expect(region.scrollTop).toBe(300);
    await act(async () => root.unmount());
    host.remove();
  });
});
