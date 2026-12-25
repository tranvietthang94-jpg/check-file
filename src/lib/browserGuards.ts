/** Files dropped outside a drop zone would make the webview open them in place
 * of the app. Returns the undo. */
export function blockStrayFileDrops(): () => void {
  const onDrag = (event: DragEvent) => {
    if (event.defaultPrevented || !event.dataTransfer?.types.includes("Files")) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = "none";
  };
  window.addEventListener("dragover", onDrag);
  window.addEventListener("drop", onDrag);
  return () => {
    window.removeEventListener("dragover", onDrag);
    window.removeEventListener("drop", onDrag);
  };
}

/** Stops the webview's own reload shortcuts and context menu ("Refresh").
 * Text fields keep the native menu for copy and paste. Returns the undo. */
export function blockBrowserReload(): () => void {
  const onKeyDown = (event: KeyboardEvent) => {
    const reload =
      event.key === "F5" ||
      ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "r");
    if (reload) event.preventDefault();
  };
  const onContextMenu = (event: MouseEvent) => {
    if (!(event.target as Element).closest("input, textarea")) event.preventDefault();
  };
  window.addEventListener("keydown", onKeyDown);
  window.addEventListener("contextmenu", onContextMenu);
  return () => {
    window.removeEventListener("keydown", onKeyDown);
    window.removeEventListener("contextmenu", onContextMenu);
  };
}
