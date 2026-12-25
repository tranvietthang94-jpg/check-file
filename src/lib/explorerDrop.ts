import type { DiskInfo } from "../types/disk";
import { normalizeWindowsPath } from "../state/disksStore";
import { DISK_DRAG_MIME, ENDPOINT_REMOVE_MIME, ENDPOINT_REORDER_MIME } from "./dragTypes";
import { droppedFilePaths } from "./tauri";

export type ExplorerDropPlan =
  | { kind: "source-path"; path: string }
  | { kind: "source-disks"; diskIds: string[] }
  | { kind: "source-selection"; root: string; paths: string[] }
  | { kind: "destination-path"; path: string }
  | { kind: "error"; message: string };

/** Some drags have no file on disk, such as a photo dragged out of a browser. */
const UNREADABLE_DROP =
  "Không đọc được đường dẫn của mục vừa thả. Hãy dùng nút “+” ở cột còn trống, mục “Thư mục Nguồn/Đích” trong menu của ổ đĩa, hoặc menu chuột phải trong Explorer/Finder.";

export function isExplorerFileDrag(transfer: DataTransfer): boolean {
  const types = Array.from(transfer.types);
  if (
    types.includes(DISK_DRAG_MIME) ||
    types.includes(ENDPOINT_REMOVE_MIME) ||
    types.includes(ENDPOINT_REORDER_MIME)
  ) {
    return false;
  }
  return types.includes("Files") || types.includes("text/uri-list");
}

export async function planExplorerDrop(
  role: "source" | "destination",
  transfer: DataTransfer,
  disks: DiskInfo[] = [],
): Promise<ExplorerDropPlan> {
  // Everything is read from `transfer` before the first await: the browser empties it then.
  const { fileCount, directoryCount } = entryKinds(transfer);
  let paths = pathsFromDataTransfer(transfer);
  if (paths.length === 0) paths = await droppedFilePaths(transfer.files).catch(() => []);
  if (paths.length === 0) {
    return { kind: "error", message: UNREADABLE_DROP };
  }
  if (role === "destination") {
    if (paths.length !== 1 || (fileCount > 0 && directoryCount === 0)) {
      return { kind: "error", message: "Đích phải là một thư mục. Hãy thả đúng một thư mục." };
    }
    return { kind: "destination-path", path: paths[0] };
  }
  if (paths.length === 1 && fileCount === 0) return { kind: "source-path", path: paths[0] };
  // Cards dropped together are one Source each, as from the Explorer menu.
  const diskIds = paths.flatMap(
    (path) =>
      disks.find((d) => normalizeWindowsPath(d.mountPoint) === normalizeWindowsPath(path))?.id ?? [],
  );
  if (diskIds.length === paths.length) return { kind: "source-disks", diskIds };
  const root = commonParent(paths);
  if (!root) {
    return { kind: "error", message: "Các mục đã thả không nằm trong cùng một thư mục." };
  }
  return { kind: "source-selection", root, paths };
}

export function pathsFromDataTransfer(transfer: DataTransfer): string[] {
  const fromUri = pathsFromUriList(transfer.getData("text/uri-list"));
  if (fromUri.length > 0) return fromUri;
  const fromPlain = transfer
    .getData("text/plain")
    .split(/\r?\n/)
    .map((line) => cleanPath(line.trim()))
    .filter(isWindowsPath);
  if (fromPlain.length > 0) return fromPlain;
  return Array.from(transfer.files)
    .map((file) => cleanPath((file as File & { path?: string }).path ?? ""))
    .filter(isWindowsPath);
}

function pathsFromUriList(value: string): string[] {
  const paths: string[] = [];
  for (const line of value.split(/\r?\n/)) {
    const path = uriToPath(line.trim());
    if (path) paths.push(path);
  }
  return paths;
}

function uriToPath(value: string): string {
  if (!value || value.startsWith("#")) return "";
  if (isWindowsPath(value)) return cleanPath(value.replace(/\//g, "\\"));
  if (!value.toLowerCase().startsWith("file:")) return "";
  let rest = value.slice("file:".length);
  try {
    rest = decodeURIComponent(rest);
  } catch {
    return "";
  }
  // An empty host or `localhost` means a local path; any other host is a UNC share.
  rest = rest.replace(/^\/\/(localhost)?(?=\/)/i, "");
  const withoutSlashes = rest.replace(/^\/+/, "");
  if (isWindowsPath(withoutSlashes)) return cleanPath(withoutSlashes.replace(/\//g, "\\"));
  if (rest.startsWith("//")) {
    return withoutSlashes.includes("/") ? cleanPath(`\\\\${withoutSlashes.replace(/\//g, "\\")}`) : "";
  }
  return rest.startsWith("/") ? cleanPath(rest) : "";
}

export function commonParent(paths: string[]): string {
  // The split below joins with `\`; a macOS path goes back to `/`.
  return paths[0]?.startsWith("/")
    ? commonWindowsParent(paths).replace(/\\/g, "/") || "/"
    : commonWindowsParent(paths);
}

function commonWindowsParent(paths: string[]): string {
  const parts = paths.map(splitWindowsPath);
  if (parts.some((part) => part.length === 0)) return "";
  const shortest = Math.min(...parts.map((part) => part.length));
  const shared: string[] = [];
  for (let index = 0; index < shortest; index += 1) {
    const piece = parts[0][index];
    if (parts.every((part) => part[index].toLowerCase() === piece.toLowerCase())) shared.push(piece);
    else break;
  }
  if (shared.length === shortest && parts.some((part) => part.length > shortest)) {
    return joinWindowsPath(shared);
  }
  if (shared.length === parts[0].length) shared.pop();
  return joinWindowsPath(shared);
}

function splitWindowsPath(path: string): string[] {
  const normalized = path.replace(/\//g, "\\").replace(/\\+$/, "");
  if (normalized.startsWith("\\\\")) {
    const rest = normalized.slice(2).split("\\");
    return rest[0] ? [`\\\\${rest[0]}`, ...rest.slice(1).filter(Boolean)] : [];
  }
  return normalized.split("\\").filter((part, index) => part.length > 0 || index === 0);
}

function joinWindowsPath(parts: string[]): string {
  if (parts.length === 0) return "";
  if (parts.length === 1 && /^[A-Za-z]:$/.test(parts[0])) return `${parts[0]}\\`;
  if (parts.length === 1 && parts[0].startsWith("\\\\")) return `${parts[0]}\\`;
  return parts.join("\\");
}

function entryKinds(transfer: DataTransfer): { fileCount: number; directoryCount: number } {
  let fileCount = 0;
  let directoryCount = 0;
  for (const item of Array.from(transfer.items ?? [])) {
    const entry = (
      item as DataTransferItem & { webkitGetAsEntry?: () => { isFile: boolean; isDirectory: boolean } | null }
    ).webkitGetAsEntry?.();
    if (!entry) continue;
    if (entry.isFile) fileCount += 1;
    if (entry.isDirectory) directoryCount += 1;
  }
  return { fileCount, directoryCount };
}

function cleanPath(path: string): string {
  if (/[\u0000-\u001F]/.test(path)) return "";
  return path;
}

function isWindowsPath(path: string): boolean {
  return /^[A-Za-z]:[\\/]/.test(path) || path.startsWith("\\\\");
}
