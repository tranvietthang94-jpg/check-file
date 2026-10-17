import { useLayoutEffect, useRef, type RefObject } from "react";

/** FLIP the disk grid when a tile leaves or comes back. The first measurement
 * is recorded without playing, so opening the window does not animate. */
export function useTileMotion(container: RefObject<HTMLElement | null>, ids: readonly string[]) {
  const previous = useRef<Map<string, DOMRect> | null>(null);
  const signature = ids.join("\0");

  useLayoutEffect(() => {
    const root = container.current;
    if (!root) return;
    const reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    const next = new Map<string, DOMRect>();
    root.querySelectorAll<HTMLElement>("[data-tile-id]").forEach((element) => {
      for (const animation of element.getAnimations()) {
        if (animation.id === "offloadkit-tile") animation.cancel();
      }
      const id = element.dataset.tileId;
      if (!id) return;
      const rect = element.getBoundingClientRect();
      const prior = previous.current;
      const before = prior?.get(id);
      if (!reduce && prior && before) {
        const dx = before.left - rect.left;
        const dy = before.top - rect.top;
        if (Math.abs(dx) > 0.5 || Math.abs(dy) > 0.5) {
          play(element, [
            { transform: `translate(${dx}px, ${dy}px)` },
            { transform: "translate(0px, 0px)" },
          ]);
        }
      } else if (!reduce && prior && !before) {
        play(element, [
          { transform: "translateY(10px)", opacity: 0 },
          { transform: "translateY(0px)", opacity: 1 },
        ]);
      }
      next.set(id, rect);
    });
    previous.current = next;
  }, [container, signature]);
}

function play(element: HTMLElement, keyframes: Keyframe[]) {
  const animation = element.animate(keyframes, { duration: 180, easing: "ease-out" });
  animation.id = "offloadkit-tile";
}
