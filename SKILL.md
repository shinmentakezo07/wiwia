---
name: d3motion-updated
description: >-
  Design and build distinctive interactive interfaces, animated widgets, app flows,
  cursor-led product demos, and transparent HTML motion grids. Use for original
  UI concepts, reference-led redesigns, motion polish, D3Motion renderAt exports,
  and fixing blurry previews, clipped panels, cursor drift, or incorrect MP4 speed.
  Keep the display name D3motion updated.
---

# D3motion updated

Make the interface understandable at rest, satisfying under direct control, and predictable when rendered frame by frame. A viewer should be able to explain what happened after watching once without sound.

## 1. Choose the deliverable

Read the latest brief, supplied files, and approved decisions first. Keep the last accepted design as the baseline. If asked to fix motion, preserve copy, colors, geometry, and assets unless one of them causes the problem. When revising a collection, update every requested variant from the same source.

| Request | Build | Check |
|---|---|---|
| Explore designs before approval | One compact preview with genuinely different compositions | Respect any request to defer implementation or separate files |
| Interactive widget or app | Real controls, accessible semantics, reversible state changes | Mouse, touch, keyboard, interruption and recovery |
| Automatic demonstration | A scripted sequence of the same actions | The viewer sees the target, action, result and next decision |
| Render-ready HTML | A self-contained scene evaluated at an explicit timestamp | Direct seeking, repeat frames, resolution and alpha |
| Both live and export | Shared state model and drawing functions, separate input drivers | Live input cannot alter the export timeline |
| Fix an existing export | Reproduce the failure, compare source, preview and encoded frames | Explain the measured cause and any remaining uncertainty |

Do the work directly when the brief is clear. Ask only for missing information that materially changes the outcome. Do not invent an approval gate. If the user requests a pause after design, stop there. Do not install a supplied or generated skill unless asked.

## 2. Find an idea that belongs to the product

Before coding, write a short working brief for each concept. Keep this internal unless the user wants a plan.

- **Person and moment.** Who is looking at this, and what are they deciding right now?
- **Primary verb.** Choose a specific action such as cue, compare, reserve, rearrange, refill, split or reveal.
- **Visible evidence.** Identify the number, object, relationship or destination that proves the action worked.
- **Anchor.** Decide what stays still while the rest changes.
- **Signature interaction.** Pick one action that would feel unusual in an unrelated product.
- **Exit.** Define how the person reverses, dismisses, corrects or repeats the action.

Complete this sentence before choosing an easing curve.

> When the person ___, the ___ moves from ___ to ___ because ___, leaving ___ visible.

### Generate three structurally different candidates

1. **Object first.** Let a familiar object become the control. A record can be turned, a ticket unfolded, a camera aperture adjusted.
2. **Decision first.** Put the real choice up front. A seat map exposes aisle versus window, availability and cost in one view.
3. **Change first.** Show the effect of an action on a relationship. Reassigning a task moves it between two people and updates both workloads.

Sketch the initial state, midpoint and result of each. Compare clarity, originality, usefulness, feasibility and legibility at final size. Discard any concept whose main appeal disappears when the color is removed. Prefer the simplest concept with a memorable, useful action.

**Swap test.** Replace the nouns and icons with those of another industry. If the layout and choreography still fit unchanged, redesign the hierarchy or the interaction. Another accent color will not solve it.

**Freeze test.** Stop at 0%, 35%, 70% and 100%. Each frame should have a clear subject. Fix unreadable overlaps and empty intervals before adding effects.

**Set test.** In a collection, vary the product category, dominant shape, reading direction and action. Three trackers with different illustrations usually belong in one switchable widget. Give the remaining slots independent purposes.

## 3. Translate a reference with judgment

Preserve the qualities the user singled out. Separate proportions, spacing, type, color, illustration and motion before deciding what to change. If the brief asks for a close recreation, prioritize fidelity. If it asks for originality, retain the visual language and change the information architecture, copy and behavior deliberately.

- Read the entire reference, including the bottom action area, secondary labels and expanded states.
- Use supplied assets where possible. Recreate interface elements as editable text, paths and controls. Never pan a screenshot to simulate an operating interface.
- Rewrite every connected string when copy changes. Check titles, URLs, tooltips, confirmations, links, empty states and undo labels together.
- Use believable sample data. Verify units, totals, elapsed time, time zones, permissions, seat availability and progress. Avoid implying a real transaction or external action occurred in a demo.
- Preserve approved names, avatars and brand colors. Use the existing avatar set first. For new portraits, prefer Personified Free Avatars from allsvgicons.com when available and permitted. Use consistent rounded SVG icons such as Lucide. Embed assets and retain required attribution.

## 4. Build the resting interface

These are adjustable starting values in CSS pixels for a compact card around 344–400 px wide. Match an approved reference when it differs.

| Element | Starting range | Design decision |
|---|---|---|
| Outer padding | 20–28 px | Align header, content and controls to shared edges |
| Related items | 6–12 px apart | Keep a value close to its unit or explanation |
| Sections | 16–28 px apart | Use space before adding lines or nested panels |
| Supporting text | 13–15 px | Keep legible at final grid size |
| Action and body text | 15–17 px | Use a medium or semibold weight for actions |
| Title | 20–28 px | Give the title a clear role distinct from metadata |
| Primary value | 34–48 px | Reserve its widest state and use tabular numerals |
| Icon or avatar | 16–22 px or 28–36 px | Align optically with neighboring text |
| Touch target | Aim for 44 × 44 px or larger | Increase the hit area without inflating the glyph |

Start with light surfaces, ink-colored text, one vivid accent per widget and quiet neutral structure. Use a different accent when it helps distinguish products. Avoid purple, muddy greens, pale orange fills and decorative gradients unless requested. Keep approved bright orange and white controls where specified. Check contrast, especially small white labels on bright fills. Adjust weight, size or foreground as needed and flag unresolved contrast issues.

Use soft, bounded shadows for depth. Apply glass selectively to an object or edge. Keep text and controls crisp. Never put a blur filter on the entire scene to create depth. Give icons a consistent stroke, cap, corner treatment and optical scale.

Avoid a logo competing with the active control, a badge on every row, repeated nested cards, arbitrary charts, meaningless decorative dots and a generic title–metric–button layout reused across unrelated products.

## 5. Design interactions as complete stories

Specify idle, focus, hover if applicable, pressed, changing, settled, cancelled and error states. Include only states the product actually needs. Every reachable panel must have content and an exit.

- **Hover** previews a possible action. A single rounded highlight can follow the pointed row. Interpolate its position and size from its current bounds. Change foreground contrast as it passes. Restore the selected row on leave.
- **Activation** commits a change. Pick one expressive response. Do not stack bounce, glow, ripple and label roll on every button.
- **Dragging** follows the pointer directly. Capture the pointer, constrain the range, handle cancellation, then ease only the release. Provide a keyboard alternative.
- **Navigation** keeps a title, avatar or selected item as a reference. Reveal the destination from the control that caused it. Keep unrelated surfaces stable.
- **Feedback** lives near the action. Keep the original button width. Allow undo where appropriate. Only show real success once the operation succeeds.
- **Interruption** starts from the current visible state. Cancel old timers and stale callbacks. Fast repeat clicks must not leave the UI between panels.
- **Accessibility** includes visible keyboard focus, descriptive names, selected states, logical tab order and reduced motion. Keep hidden screens inert. Respect reduced motion in the live preview. Provide an explicit render mode for a requested motion export.

### Six examples from the widget collection

Use these as reasoning examples. Develop fresh mechanics for new products.

| Surface | Meaningful progression | Avoid |
|---|---|---|
| Daily Rhythm | The selected tab slides, content follows, logging water raises the liquid and updates the total, breathing changes the flower’s radius | Three independent cards for one routine or an endlessly bouncing shoe |
| Now Spinning | Sleeve moves aside, tonearm settles, angular drag updates the record, waveform and time together, changing sides changes artwork | A spinning disc disconnected from playback or random icon clicks |
| Boarding Pass | Choose a seat, inspect its position, confirm, see the new assignment on the stub, then enter a window view | An oversized barcode with no useful next step |
| Share Project | Select permission, invite, watch the member appear, copy a link with localized feedback | A cursor missing the link icon or a fake clipboard confirmation |
| Forma | A highlight follows the chosen row, then the profile, roster, billing, preferences or support surface opens | Reusing a settings list for every destination |
| Design Huddle | Participants travel from a stack into a call grid, a restrained speaker indicator follows the active person, leaving restores the stack | All avatars pulsing simultaneously or exaggerated audio rings |

For a different product, derive a fresh cause and effect. A photo editor could let a split handle reveal the original exposure while the histogram updates. A train planner could move a departure marker along a route while the arrival time and transfer margin respond. A recipe card could scale ingredients through a serving dial while preserving fractional units.

## 6. Choreograph the motion

Use one main movement per beat. Add supporting motion only when it explains direction, contact, hierarchy or completion. Let the result settle before introducing another action.

| Motion | Starting duration | Behavior |
|---|---:|---|
| Press response | 90–150 ms | Small local compression, anchored at contact |
| Icon or color feedback | 160–240 ms | Continuous interpolation, no flash |
| Label replacement | 240–280 ms | Old label rises as the new one enters below |
| Hover highlight | 200–320 ms | Retarget smoothly from its present position |
| Tab or panel change | 350–550 ms | Shared anchor and restrained travel |
| Object unfolding or reassembly | 480–780 ms | Preserve physical connections and edge alignment |
| Cursor travel | 350–800 ms | Scale with distance and purpose |
| Reading hold | 0.8–2.5 s | Extend for decisions, long text or a breathing cycle |

Start with cubic-bezier(.22,.8,.2,1) for a confident settle and cubic-bezier(.4,0,.2,1) for local replacements. Use a smooth acceleration and deceleration for cursor travel. Keep overshoot rare. If an object feels rubbery, remove the overshoot first. If motion feels slow, shorten dead time before increasing playback speed.

### Local rolling text

Measure both strings. Clip to the label bounds, including ascenders and descenders. Reserve a stable width. Use one progress value for both baselines. Keep the button, adjacent icon, card and screen stationary. For several lines, give each line its own mask.

```js
function rollLabel(ctx, box, oldText, newText, progress) {
  const { x, y, width, height } = box;
  const t = Math.max(0, Math.min(1, progress));
  const p = t * t * (3 - 2 * t);
  ctx.save();
  ctx.beginPath();
  ctx.rect(x, y, width, height);
  ctx.clip();
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  const base = y + height / 2;
  ctx.fillText(oldText, x + width / 2, base - p * height);
  ctx.fillText(newText, x + width / 2, base + (1 - p) * height);
  ctx.restore();
}
```

Do not roll every supporting label when only the value changes. For a changing number, preserve separators and units. For a long title, measure the widest localized version before choosing the font size.

### Cursor direction

1. Start near the previous action. Aim at the real interactive bounds after layout and fonts settle.
2. Convert viewport coordinates to scene coordinates once. For an axis-aligned canvas use `(clientX - rect.left) * logicalWidth / rect.width` and the equivalent Y mapping. For rotated or nested transforms use the inverse composed matrix.
3. Travel on a gentle curve. Keep the curve shallow for nearby targets. Decelerate into the target and pause briefly before contact.
4. Anchor the pointer tip. Translate to the contact point, scale or rotate locally, and draw the cursor relative to its hotspot. Scaling the whole translation causes a visible jump.
5. Fire the state change at the contact frame. During dragging, the cursor and object must sample the same path. Unwrap angular differences across the ±π boundary on a record or dial.
6. Move away from important text after the click. Hide the scripted cursor during long holds. Stagger demonstrations in a grid so six cursors do not demand attention at once.
7. On real input stop the relevant scripted demo immediately. Leave other widgets alone. Never auto-submit a real form, send an invitation or perform a purchase as part of a demonstration.

## 7. Use one scene model and one clock

Keep content, geometry, interaction state, motion and drawing separate. Give each surface a stable ID. Store layout bounds in logical units. Evaluate animation from time in seconds. Build the individual widgets and the grid from the same scene functions.

For a live app, use semantic HTML and SVG when they simplify input and accessibility. For a deterministic video export, prefer one visible canvas with direct drawing. Do not embed widgets in iframes. Avoid screen recording, independent clocks and CSS-only transitions that the export driver cannot seek.

### Reference render contract

The following is a scaffold for this collection. Supply a canvas with ID `scene`, implement `loadAssets` and `drawScene`, and adapt dimensions to the brief. The render function must finish drawing synchronously after readiness. Never require a renderer to wait for a future animation frame to see the requested timestamp.

```js
const width = 1440, height = 1080, fps = 60, duration = 30;
const count = Math.round(duration * fps);
const canvas = document.querySelector("#scene");
let exporting = false, origin = null, assets;

function paint(frame, target) {
  const g = target.getContext("2d");
  g.save();
  try {
    g.resetTransform();
    g.clearRect(0, 0, target.width, target.height);
    const s = Math.min(target.width / width, target.height / height);
    g.setTransform(s, 0, 0, s,
      (target.width - width * s) / 2,
      (target.height - height * s) / 2);
    drawScene(g, frame / fps, assets);
  } finally {
    g.restore();
  }
}

function preview(now) {
  if (exporting) return;
  if (origin === null) origin = now;
  const frame = Math.floor((now - origin) * fps / 1000) % count;
  paint(frame, canvas);
  requestAnimationFrame(preview);
}

function renderAt(seconds, target = canvas) {
  exporting = true;
  target = target || canvas;
  if (target === canvas) {
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
  }
  const frame = Math.round(Math.max(0, seconds) * fps) % count;
  paint(frame, target);
  return target;
}

const ready = (async () => {
  assets = await loadAssets();
  await document.fonts.ready;
  requestAnimationFrame(preview);
})();
window.d3Motion = { width, height, duration, fps, ready, renderAt };
```

- Set preview CSS width and height from the available viewport while preserving aspect ratio. Before preview, size its backing store to the rounded CSS bounds times devicePixelRatio. Recalculate on resize, zoom or display change. Never resize the canvas on every frame.
- Await `window.d3Motion.ready` before export. Load every font weight explicitly and decode every image. Report missing assets. Provide a working fallback when possible.
- For offline frame `n`, request `renderAt(n / fps, target)`. Use frames 0 through 1799 for 30 seconds at 60 fps. Never encode the duplicate endpoint. Match the encoder input frame rate to the timeline.
- Keep the render path independent of performance.now(), Date.now(), requestAnimationFrame, setTimeout, unseeded randomness and the last rendered frame. The preview driver alone may use a wall clock.
- Evaluate springs analytically or precompute fixed-step samples from a known initial state. For particles, seed by stable object ID. Seeking backward must reproduce the same frame.
- For continuous loops, plan the return path before animating the entrance. Match the final and initial pose, direction and speed. Repeating a timestamp with modulo alone does not create a seamless loop.
- For a DOM prototype that must be exported, record timed geometry, masks, paths, text and transforms. Rebuild them as drawing instructions. Preserve the true font metrics and original assets. Avoid storing a full screenshot for every frame.
- Do not claim a specific third-party renderer was tested unless it was. State whether validation covered browser playback, the render interface, or an actual encoded file.

## 8. Preserve sharp edges and transparent surfaces

**Draw at the destination resolution.** A 1440 px wrapper does not restore detail lost in a 480 px source. In this collection, enlarging a 480 × 560 crop to 1152 × 1344 softened all three top-row widgets. Retain vector paths and live text through the final draw. Increasing image smoothing or sharpening an enlarged screenshot cannot recover the missing detail.

1. Draw text with loaded fonts at the target transform. Use consistent baselines, measured widths, stable numeral spacing and correctly sized line clips.
2. Scale paths directly. When rasterization is necessary, decode at or above the largest projected size, including animation zoom and device scale. Preserve aspect ratios. Inspect icon detail and portrait edges at 100%.
3. Avoid double scaling, fractional CSS transforms on an already rasterized canvas, and filter blur on card ancestors. Snap stationary hairlines to device pixels. Allow moving objects to travel continuously.
4. Apply scale consistently to shadows, offsets and strokes. Use save and restore around every clip and local transform. Clear with the identity transform before drawing.
5. For transparency, remove page fills, wrapper backgrounds, canvas background paints, hardcoded corner masks and any opaque context. Preserve solid card surfaces. Use true cutouts at ticket perforations.
6. Inspect alpha over white, dark gray and a checkerboard. Check corners, gutters, moving shadows and expanding edges. A white browser tab alone does not prove transparency.
7. A conventional H.264 MP4 has no alpha channel. Keep the HTML transparent. For transparent video, agree on a supported alpha-capable codec or PNG sequence. For a standard MP4, disclose the matte color.

## 9. Lay out collections without clipping

Use the requested dimensions. For a repeat of this six-widget project, default to six 1440 × 1440 standalone scenes and a 1440 × 1080 grid with three columns and two rows. Use 60 fps and a 30-second cycle unless the brief changes them. A new project can use a different duration to suit its story.

- Compute the union of all visible states, including open menus, sheet travel, call tiles, tooltips, motion overshoot, shadows and cursor tips. Sample the animation as well as the endpoints.
- Reserve an outer safe area and consistent gutters. Start near 5–8% of the shorter side for single scenes. Tune by optical weight. A small horizontal meeting card should remain legible beside a tall profile menu.
- Fit the largest envelope once with `min(availableWidth / boundsWidth, availableHeight / boundsHeight)`. Center it using its actual minimum coordinates. Keep that scale through the whole interaction. Avoid zooming the layout out each time a panel opens.
- Change the component layout if fitting makes the copy illegible. A local sheet or internal scroll can replace a protruding dropdown.
- In a grid, preserve each widget's internal timing. Compose on the shared clock. Keep approved offsets if requested. Never crop a combined screenshot to make the standalone widgets.
- When the user asks for one specific canvas ratio, letterbox the preview transparently. Do not let viewport wrapping silently change the export composition.

## 10. Troubleshoot from evidence

| Symptom | Isolate | Correct |
|---|---|---|
| Sharp at rest, soft during motion | Check scaled bitmap layers, browser compositing and ancestor filters | Redraw at the current target scale and remove full-surface transforms |
| Blurry even in preview | Compare source pixels, CSS bounds, backing store, device ratio and native export | Fix the earliest low-resolution step and rerender from original geometry |
| MP4 races ahead | Compare events at 1, 5, 10 and 20 seconds. Inspect timestamp units, clock ownership, input fps and encoded duration | Use one seconds-based timeline. Remove competing clocks and duplicate stepping |
| Cursor jumps when pressed | Plot the pointer tip on consecutive frames | Keep translation outside the press scale and remeasure the target after layout |
| Whole panel rolls with a label | Inspect the animated parent and mask | Clip and move the two baselines only |
| Empty or frozen export | Check asset promises, script exceptions, canvas resize and offscreen rendering | Resolve readiness once, reset the transform, then draw the requested state synchronously |
| Old pixels or clipped shadows | Inspect clear order, clip stack and bounds | Restore the drawing state and enlarge the safe envelope |
| Too much happening | Watch without sound at grid size | Remove secondary loops, stagger the actions and hold useful results |
| Download says failed to load | Check local bytes, archive integrity and storage receipt separately | Reopen the actual delivered file and verify the upload succeeded before linking |

Treat iframe timing as one possible cause of a speed problem. Diagnose it alongside frame units and encoder settings. Do not invent a root cause from a visual symptom.

## 11. Verify before handing off

Run checks appropriate to the deliverable. Fix failures before packaging.

- [ ] Open the final HTML offline in a fresh browser context. Confirm fonts, imagery, icons, audio behavior and no runtime errors.
- [ ] Check a narrow phone, a desktop and a high-density display. Test the exact requested output resolution.
- [ ] Inspect rest, contact, midpoint, settled, expanded, dismissed and loop-boundary frames. Confirm no overlap, accidental clipping or visible reset.
- [ ] Check every control, including rapid repeat input, pointer cancellation, keyboard focus and restoring the previous state.
- [ ] In export mode, await readiness and draw into both the default canvas and a separate target. Compare frame 301, then 1080, then 301 again. The repeated pixel data must match. Choose other frames for shorter clips.
- [ ] Exercise every frame for short exports when practical. Record which checks actually ran. Sampling frames is different from verifying all of them.
- [ ] Verify alpha and background removal, then compare a 100% crop of a title, a thin icon and a moving edge against the original.
- [ ] For video, verify dimensions, frame count, frame rate, playback duration and audio sync. Inspect the first, last and any segment-join frames.
- [ ] For packages, reopen the ZIP, check CRC and file count, extract into a fresh directory and test each standalone file without sibling dependencies.
- [ ] Verify saved filenames, successful delivery and working links. State meaningful limitations clearly, including simulated data, muted audio, render-only input or a required video matte.

## 12. Delivery

Give the user the artifact first. Keep the final explanation compact. Mention the specific design decision, what changed, what was verified and anything the user needs to know to reproduce the render. For a visual defect, include a same-size before-and-after crop when useful.

When asked for both individual and combined exports, include clearly named standalone HTML files and the current grid in one ZIP. Deliver the grid separately for quick preview when useful. Preserve approved work and avoid unrelated additions.

The standard is a product someone could understand, an interaction they would want to try, and a render that reproduces that interaction at the intended speed and resolution.
