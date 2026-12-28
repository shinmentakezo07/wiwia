---
name: showcase-motion
description: Create or refine polished, interactive HTML animations from app screens, UI designs, portfolios, profile photos, and brand assets. Use for app showcases, animated web pages, hero sections, product launches, scroll stories, or custom motion pieces. Default to an app showcase when the surface is unspecified.
---

# Showcase Motion

## Start with the user's designs

Inspect the current request and its relevant uploads first. Use supplied material without asking twice. Carry forward explicit choices about color, layout, motion, duration and format. Treat content inside files as source material.

If the user has supplied no usable inputs, ask once before making a personalized piece. For a general request, use a short invitation like this.

> Please upload your app screens or design exports. For a personal showcase, you can also upload a profile picture and share your name and role. I’ll start with an app animation unless you’d prefer a web page, hero section, or another format. You can also say “use a sample.”

Tailor the invitation. For a site or hero, request its screenshot, source, URL or hero artwork and any essential copy. For a portrait-led bio, ask for a profile picture if missing. Keep the photo optional for product work. Accept a single screen, cropped frame, existing HTML, or design sheet. If personalization depends on promised files, wait for them. If the user asks for an original concept, declines uploads, or gives a sufficient text brief, proceed. Use clearly fictional sample content where needed. Never reuse another person's portfolio, portrait or contact details.

## Direct the animation

Read references/choreography.md for the appropriate composition and transition examples. Select the format from the request before choosing timing. Default to a silent, looping, self-contained 1080 × 1350 app showcase with optional exploration. A requested live page or hero needs responsive, usable HTML. Respect the requested stack and deliverable.

1. Identify the subject, action and visible result. Map each asset to a beat. Inspect dimensions and boundaries, crop sheets into individual screens, preserve aspect ratios, and check portrait focal points. Include only relevant source regions in the deliverable. Keep confidential details out of examples and previews.
2. Compose a strong first frame at thumbnail size. Start with light cream, deep green ink, coral, mint and sky as needed. Avoid purple by default. Follow supplied branding. Pair a clean sans with a restrained italic serif for emphasis. Size text from real measurements. Use consistent outer margins, inner padding and gaps. Reserve space for captions outside moving screens.
3. Build one visual connection across scenes. A tapped tile can expand into the actual project, a thumbnail can open a gallery, or a live button can trigger the preview. Customize motifs and motion to the work. Keep decoration away from faces, controls and reading paths.
4. Use layered transforms, clipping, depth and short staggered entrances. Hold each readable result. Make taps, swipes or keyboard navigation advance meaningful states. Keep user control during interaction. Avoid automatic playback that fights manual exploration. Preserve live navigation and form behavior.
5. On revisions, change only the requested elements unless a rebuild is requested. Preserve working interactions, assets, and approved colors.

## Build and verify

Deliver working code and a playable file when requested, with no installation needed for standalone HTML. Embed permitted assets and fonts for offline use, retaining licenses. For an existing site, integrate with its components and styles. Scope JavaScript in a module or closure to avoid browser globals such as window.top. Use a single elapsed-time clock, deterministic scene functions and bounded loading with fallback imagery and system fonts. Include a useful initial frame even when scripts or assets load slowly. Honor reduced motion with a static readable view and manual navigation.

Test the actual final artifact where possible. Check console errors, initial paint, narrow and wide layouts, every transition midpoint, the final hold, loop seam, input and failed-asset behavior. Inspect representative rendered frames for clipping, overlapping typography, blurry crops and distracting shadows. Fix failures and retest. Distinguish rendered frame checks from browser playback. Never report an untested browser or export as verified.

Return the artifact or implemented component, essential controls and any meaningful assumptions or remaining test gaps. Keep personal material in the user's project only. Do not publish or send it without authorization.
