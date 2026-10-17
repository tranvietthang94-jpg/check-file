import type { DragEvent } from "react";

/** A short-lived label that follows the pointer while a disk is dragged. */
export function setDriveDragGhost(event: DragEvent, label: string) {
  const ghost = document.createElement("div");
  ghost.textContent = label;
  ghost.setAttribute("aria-hidden", "true");
  ghost.style.position = "fixed";
  ghost.style.top = "-1000px";
  ghost.style.left = "-1000px";
  ghost.style.padding = "10px 14px";
  ghost.style.borderRadius = "10px";
  ghost.style.background = "#232327";
  ghost.style.color = "#ececf0";
  ghost.style.font = "600 13px sans-serif";
  ghost.style.opacity = "0.9";
  ghost.style.pointerEvents = "none";
  document.body.appendChild(ghost);
  event.dataTransfer.setDragImage(ghost, 16, 16);
  window.setTimeout(() => ghost.remove(), 0);
}
