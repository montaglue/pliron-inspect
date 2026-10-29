// Zooming by scrolling, shared by the profile views. Scrolling sideways (a
// trackpad's sideways swipe, a tilt or thumb wheel, Shift+wheel) zooms at the
// cursor, and so does scrolling up and down where a view asks for it; left
// and up zoom in. React's wheel handlers cannot stop the page from scrolling
// (or a sideways swipe from going back a page), so the listener is native.

import { useEffect, useLayoutEffect, useRef, type RefObject } from "react";

/** A visible window along one axis, in the view's own units. */
export type Extent = { from: number; to: number };

/** Pixels per wheel delta unit, by `WheelEvent.deltaMode` (pixels, lines, pages). */
const PIXELS = [1, 16, 800];
/** How fast scrolling zooms: a 120-pixel notch zooms about 1.6×. */
const RATE = 0.004;

/**
 * What `event` scales the visible span by (below 1 zooms in), or null when
 * it is not a zoom: it scrolls more up and down than sideways and the view
 * does not zoom on `vertical` scrolling.
 */
export function wheelZoom(event: WheelEvent, vertical: boolean): number | null {
  const scale = PIXELS[event.deltaMode] ?? 1;
  const dx = event.deltaX * scale;
  const dy = event.deltaY * scale;
  const delta = Math.abs(dx) >= Math.abs(dy) ? dx : vertical ? dy : 0;
  return delta === 0 ? null : Math.exp(delta * RATE);
}

/**
 * `view` scaled by `factor` around the point `at` of the way across it
 * (0..1), which stays under the cursor; the span stays within `min` and
 * `length`, and the window within 0..`length`.
 */
export function zoomAt(view: Extent, at: number, factor: number, min: number, length: number): Extent {
  const span = view.to - view.from;
  const next = Math.min(length, Math.max(min, span * factor));
  const point = view.from + at * span;
  const from = Math.max(0, Math.min(point - at * next, length - next));
  return { from, to: from + next };
}

/** Call `handler` on wheel events over `ref`'s element, which it may cancel. */
export function useWheel(ref: RefObject<HTMLElement | null>, handler: (event: WheelEvent) => void) {
  const latest = useRef(handler);
  useLayoutEffect(() => {
    latest.current = handler;
  });
  useEffect(() => {
    const element = ref.current;
    if (!element) return;
    const listener = (event: WheelEvent) => latest.current(event);
    element.addEventListener("wheel", listener, { passive: false });
    return () => element.removeEventListener("wheel", listener);
  }, [ref]);
}
