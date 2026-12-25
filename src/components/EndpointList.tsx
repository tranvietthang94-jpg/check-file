import { useRef, useState } from "react";
import { open as openFolderDialog } from "@tauri-apps/plugin-dialog";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { DriveIcon, isCloudDisk } from "./icons/DriveIcon";
import { Panel } from "./ui/Panel";
import { SectionHeading } from "./ui/SectionHeading";
import { IconButton } from "./ui/IconButton";
import { DiskContextMenu, type DiskContextMenuItem } from "./DiskContextMenu";
import { NetworkDriveDialog } from "./NetworkDriveDialog";
import {
  ArrowRightLeft,
  ArrowUpFromLine,
  ChevronDown,
  ChevronUp,
  CircleOff,
  ExternalLink,
  FolderInput,
  HardDrive,
  Menu as MenuIcon,
  Plus,
  ShieldCheck,
  Tag,
  Trash2,
} from "./icons";
import { DISK_DRAG_MIME, ENDPOINT_REMOVE_MIME, ENDPOINT_REORDER_MIME } from "../lib/dragTypes";
import { isExplorerFileDrag, planExplorerDrop, type ExplorerDropPlan } from "../lib/explorerDrop";
import { setDriveDragGhost } from "../lib/dragGhost";
import { ejectDisk } from "../lib/tauri";
import { formatCapacity, pathLabel } from "../lib/format";
import { cn } from "../lib/cn";
import { diskForPath, useDisksStore } from "../state/disksStore";
import { useMhlVerifyStore } from "../state/mhlVerifyStore";
import { useTransfersStore } from "../state/transfersStore";
import type { DiskInfo, Endpoint } from "../types/disk";
import type { TransferJob } from "../types/job";

/** Filled blue pill for a manually-typed label, a white-outline pill for an
 * Auto Label -- mirrors OffShoot's label badges. */
function labelPillClass(endpoint: Endpoint): string {
  return endpoint.isAutoLabel
    ? "border-2 border-white bg-transparent text-white"
    : "border border-blue-600 bg-blue-600 text-white";
}

interface EndpointListProps {
  title: string;
  endpoints: Endpoint[];
  disks: DiskInfo[];
  onRemove: (endpointId: string) => void;
  onLabelChange: (endpointId: string, label: string) => void;
  onPathChange: (endpointId: string, path: string) => void;
  onBrowse?: (path: string) => void;
  /** "in use" (Sources) vs "free" (Destinations) -- matches which stat
   * OffShoot surfaces under the label on each side. */
  usageKind?: "used" | "free";
  /** Called with the dragged disk's id when it's dropped here -- typically
   * wired straight to the same store action the "+ Source/Destination"
   * buttons already use, so drag-and-drop is just another way to do the
   * exact same thing. */
  onDropDisk?: (diskId: string) => void;
  /** Accept a file or folder drop from Explorer. `dragDropEnabled` stays off so
   * this HTML5 drop does not steal the in-app disk drag. */
  pathDrop?: "source" | "destination";
  /** Drag one row onto another to reorder the list in place -- only wired
   * up for Destinations, where list order doubles as Cascade hop order. */
  onReorder?: (fromDiskId: string, toDiskId: string, placement?: "before" | "after") => void;
  /** Jumps to the verify results after "Xác minh" is chosen from a card menu. */
  onVerifyRequested?: () => void;
}

export function EndpointList({
  title,
  endpoints,
  disks,
  onRemove,
  onLabelChange,
  onPathChange,
  onBrowse,
  usageKind = "used",
  onDropDisk,
  pathDrop,
  onReorder,
  onVerifyRequested,
}: EndpointListProps) {
  const sources = useDisksStore((s) => s.sources);
  const destinations = useDisksStore((s) => s.destinations);
  const addSource = useDisksStore((s) => s.addSource);
  const addDestination = useDisksStore((s) => s.addDestination);
  const addSourcePath = useDisksStore((s) => s.addSourcePath);
  const addSourceSelection = useDisksStore((s) => s.addSourceSelection);
  const addDestinationPath = useDisksStore((s) => s.addDestinationPath);
  const removeSource = useDisksStore((s) => s.removeSource);
  const removeDestination = useDisksStore((s) => s.removeDestination);
  const insertDestinationAfter = useDisksStore((s) => s.insertDestinationAfter);
  const runVerify = useMhlVerifyStore((s) => s.runVerify);
  const jobs = useTransfersStore((s) => s.jobs);
  const [dragOver, setDragOver] = useState(false);
  const [explorerAdorner, setExplorerAdorner] = useState<{ x: number; y: number } | null>(null);
  const [dropMessage, setDropMessage] = useState<string | null>(null);
  const [reorderOver, setReorderOver] = useState<{ endpointId: string; placement: "before" | "after" } | null>(null);
  const [ejecting, setEjecting] = useState<Record<string, boolean>>({});
  const [ejectError, setEjectError] = useState<Record<string, string>>({});
  const [contextMenu, setContextMenu] = useState<{ x: number; y: number; endpointId: string } | null>(
    null,
  );
  const [editingLabelDiskId, setEditingLabelDiskId] = useState<string | null>(null);
  const [labelDraft, setLabelDraft] = useState("");
  const [networkDialog, setNetworkDialog] = useState<null | "map" | "disconnect">(null);
  const seenEndpointIds = useRef<Set<string> | null>(null);
  const freshEndpointIds = new Set<string>();
  if (seenEndpointIds.current === null) {
    seenEndpointIds.current = new Set(endpoints.map((endpoint) => endpoint.id));
  } else {
    for (const endpoint of endpoints) {
      if (!seenEndpointIds.current.has(endpoint.id)) freshEndpointIds.add(endpoint.id);
      seenEndpointIds.current.add(endpoint.id);
    }
    for (const id of [...seenEndpointIds.current]) {
      if (!endpoints.some((endpoint) => endpoint.id === id)) seenEndpointIds.current.delete(id);
    }
  }

  async function handleEject(disk: DiskInfo) {
    setEjecting((prev) => ({ ...prev, [disk.id]: true }));
    setEjectError((prev) => ({ ...prev, [disk.id]: "" }));
    try {
      await ejectDisk(disk.mountPoint);
    } catch (err) {
      setEjectError((prev) => ({ ...prev, [disk.id]: String(err) }));
    } finally {
      setEjecting((prev) => ({ ...prev, [disk.id]: false }));
    }
  }

  function startEditingLabel(endpoint: Endpoint) {
    setEditingLabelDiskId(endpoint.id);
    setLabelDraft(endpoint.label);
  }

  function commitLabelEdit(endpoint: Endpoint) {
    setEditingLabelDiskId(null);
    // Clicking in and out is not an edit: it would freeze an auto label as manual.
    if (labelDraft.trim() === endpoint.label) return;
    onLabelChange(endpoint.id, labelDraft.trim());
  }

  async function chooseFolderPath(diskId: string, fallbackMountPoint?: string) {
    const folder = await openFolderDialog({ directory: true, defaultPath: fallbackMountPoint });
    if (!folder || Array.isArray(folder)) return;
    onPathChange(diskId, folder);
  }

  /** Real OffShoot's "+" in an empty Sources/Destinations zone opens a
   * native folder picker directly (not tied to a disk card the user already
   * see) -- matched here by finding which recognized disk the chosen folder
   * lives under, then reusing the exact same `onDropDisk`+`onPathChange`
   * calls a drag-and-drop already triggers. A folder on no listed disk (a
   * network share) is added by path alone. */
  async function handleAddViaPicker() {
    if (!onDropDisk) return;
    const folder = await openFolderDialog({ directory: true });
    if (!folder || Array.isArray(folder)) return;
    const disk = diskForPath(folder, disks);
    if (disk) {
      onDropDisk(disk.id);
      onPathChange(disk.id, folder);
    } else if (pathDrop === "destination") addDestinationPath(folder);
    else addSourcePath(folder);
  }

  function applyExplorerDrop(planned: ExplorerDropPlan) {
    if (planned.kind === "error") {
      setDropMessage(planned.message);
      return;
    }
    if (planned.kind === "source-disks") {
      planned.diskIds.forEach(addSource);
      setDropMessage(null);
      return;
    }
    const result =
      planned.kind === "source-path"
        ? addSourcePath(planned.path)
        : planned.kind === "source-selection"
          ? addSourceSelection(planned.root, planned.paths)
          : addDestinationPath(planned.path);
    setDropMessage(result.ok ? null : result.error);
  }

  function markDiskUnused(diskId: string | null, endpointId: string) {
    if (!diskId) {
      onRemove(endpointId);
      return;
    }
    for (const source of sources) {
      if (source.diskId === diskId) removeSource(source.id);
    }
    for (const destination of destinations) {
      if (destination.diskId === diskId) removeDestination(destination.id);
    }
  }

  function diskIsBusy(disk: DiskInfo): boolean {
    return Object.values(jobs).some(
      (job: TransferJob) =>
        (job.status === "queued" || job.status === "copying") &&
        (job.sourcePath.startsWith(disk.mountPoint) || job.destinationPath.startsWith(disk.mountPoint)),
    );
  }

  function buildMenuItems(endpoint: Endpoint, disk: DiskInfo | undefined): DiskContextMenuItem[] {
    const iconClass = "h-3.5 w-3.5";
    const index = endpoints.indexOf(endpoint);
    const isSource = disk ? sources.some((source) => source.diskId === disk.id) : false;
    const isDestination = disk ? destinations.some((destination) => destination.diskId === disk.id) : false;
    const cascadeFrom = destinations.filter((destination) => destination.diskId !== disk?.id);
    const items: DiskContextMenuItem[] = [
      {
        label: "Sửa nhãn…",
        icon: <Tag className={iconClass} />,
        onSelect: () => startEditingLabel(endpoint),
      },
      {
        label: "Đường dẫn thư mục…",
        icon: <FolderInput className={iconClass} />,
        onSelect: () => chooseFolderPath(endpoint.id, disk?.mountPoint),
      },
      {
        label: "Đặt làm Nguồn",
        icon: <Plus className={iconClass} />,
        separatorBefore: true,
        disabled: !disk || isSource,
        onSelect: () => disk && addSource(disk.id),
      },
      {
        label: "Đặt làm Đích",
        icon: <Plus className={iconClass} />,
        disabled: !disk || isDestination,
        onSelect: () => disk && addDestination(disk.id),
      },
      {
        label: "Đặt làm không dùng",
        icon: <CircleOff className={iconClass} />,
        onSelect: () => markDiskUnused(disk?.id ?? endpoint.diskId, endpoint.id),
      },
      {
        label: "Nối tiếp từ",
        icon: <ArrowRightLeft className={iconClass} />,
        separatorBefore: true,
        disabled: !disk || cascadeFrom.length === 0,
        children: cascadeFrom.map((destination) => ({
          label:
            destination.label ||
            disks.find((candidate) => candidate.id === destination.diskId)?.name ||
            pathLabel(destination.path),
          onSelect: () => disk && insertDestinationAfter(disk.id, destination.id),
        })),
      },
      ...(onReorder
        ? [
            {
              label: "Chuyển lên",
              icon: <ChevronUp className={iconClass} />,
              disabled: index === 0,
              onSelect: () => onReorder(endpoint.id, endpoints[index - 1].id, "before"),
            },
            {
              label: "Chuyển xuống",
              icon: <ChevronDown className={iconClass} />,
              disabled: index === endpoints.length - 1,
              onSelect: () => onReorder(endpoint.id, endpoints[index + 1].id, "after"),
            },
          ]
        : []),
      {
        label: "Xác minh",
        icon: <ShieldCheck className={iconClass} />,
        onSelect: () => {
          runVerify(endpoint.path, "folder");
          onVerifyRequested?.();
        },
      },
      {
        label: "Mở trong Explorer",
        icon: <ExternalLink className={iconClass} />,
        onSelect: () => revealItemInDir(endpoint.path).catch(console.error),
      },
    ];
    if (onBrowse) {
      items.push({
        label: "Xem clip",
        icon: <ExternalLink className={iconClass} />,
        onSelect: () => onBrowse(endpoint.path),
      });
    }
    if (disk?.isRemovable) {
      items.push({
        label: ejecting[disk.id] ? "Đang tháo…" : "Tháo",
        icon: <ArrowUpFromLine className={iconClass} />,
        disabled: ejecting[disk.id] || diskIsBusy(disk),
        onSelect: () => handleEject(disk),
      });
    }
    items.push(
      {
        label: "Ánh xạ ổ mạng…",
        icon: <HardDrive className={iconClass} />,
        separatorBefore: true,
        onSelect: () => setNetworkDialog("map"),
      },
      {
        label: "Ngắt ổ mạng…",
        icon: <ArrowUpFromLine className={iconClass} />,
        onSelect: () => setNetworkDialog("disconnect"),
      },
      {
        label: "Xóa",
        icon: <Trash2 className={iconClass} />,
        separatorBefore: true,
        danger: true,
        onSelect: () => onRemove(endpoint.id),
      },
    );
    return items;
  }

  const contextMenuEndpoint = contextMenu
    ? endpoints.find((e) => e.id === contextMenu.endpointId)
    : undefined;

  return (
    <Panel
      as="section"
      data-testid={title === "Nguồn" ? "sources-drop-zone" : title === "Đích" ? "destinations-drop-zone" : undefined}
      className={cn(
        "flex h-full min-h-[32rem] flex-col gap-3 border-transparent bg-transparent p-3 shadow-none",
        endpoints.length === 0 && onDropDisk && "!border-dashed !border-neutral-700",
        dragOver && "!border-green-500 !bg-neutral-800/40",
      )}
      onDragOver={(e) => {
        const explorer = Boolean(pathDrop) && isExplorerFileDrag(e.dataTransfer);
        const internal = Boolean(onDropDisk) && Array.from(e.dataTransfer.types).includes(DISK_DRAG_MIME);
        if (!explorer && !internal) return;
        e.preventDefault();
        setDragOver(true);
        if (explorer) setExplorerAdorner({ x: e.clientX + 14, y: e.clientY + 16 });
      }}
      onDragLeave={(e) => {
        if (e.currentTarget.contains(e.relatedTarget as Node | null)) return;
        setDragOver(false);
        setExplorerAdorner(null);
      }}
      onDrop={(e) => {
        if (pathDrop && isExplorerFileDrag(e.dataTransfer)) {
          e.preventDefault();
          setDragOver(false);
          setExplorerAdorner(null);
          void planExplorerDrop(pathDrop, e.dataTransfer, disks).then(applyExplorerDrop);
          return;
        }
        if (!onDropDisk) return;
        e.preventDefault();
        setDragOver(false);
        const diskId = e.dataTransfer.getData(DISK_DRAG_MIME);
        if (diskId) onDropDisk(diskId);
      }}
    >
      <SectionHeading>{title}</SectionHeading>
      {dropMessage && (
        <p role="alert" data-testid="explorer-drop-message" className="text-xs text-red-400">
          {dropMessage}
        </p>
      )}
      {explorerAdorner && (
        <div
          data-testid="explorer-drag-adorner"
          className="pointer-events-none fixed z-50 rounded border border-neutral-700 bg-neutral-900 px-2 py-1 text-xs text-neutral-100 shadow-lg"
          style={{ left: explorerAdorner.x, top: explorerAdorner.y }}
        >
          Thả để thêm vào {title}
        </div>
      )}
      {endpoints.length === 0 && onDropDisk && (
        <button
          type="button"
          aria-label={`Thêm ${title}`}
          title={`Thêm ${title}`}
          onClick={handleAddViaPicker}
          className="flex min-h-72 flex-1 items-center justify-center rounded-md text-neutral-500 hover:text-neutral-200"
        >
          <Plus className="h-8 w-8" />
        </button>
      )}
      <ul className="flex flex-1 flex-col items-stretch gap-4 overflow-y-auto">
        {endpoints.map((endpoint, index) => {
          const disk = disks.find((d) => d.id === endpoint.diskId);
          const displayName =
            endpoint.label || (endpoint.id === endpoint.diskId ? disk?.name : undefined) || pathLabel(endpoint.path);
          return (
            <li
              key={endpoint.id}
              data-testid={title === "Nguồn" ? "source-endpoint-card" : "destination-endpoint-card"}
              draggable
              onDragStart={(e) => {
                e.dataTransfer.setData(ENDPOINT_REMOVE_MIME, endpoint.id);
                e.dataTransfer.effectAllowed = "move";
                if (onReorder) e.dataTransfer.setData(ENDPOINT_REORDER_MIME, endpoint.id);
                setDriveDragGhost(e, displayName);
              }}
              onDragOver={(e) => {
                if (!onReorder) return;
                e.preventDefault();
                e.stopPropagation();
                const rect = e.currentTarget.getBoundingClientRect();
                const placement = e.clientY < rect.top + rect.height / 2 ? "before" : "after";
                setReorderOver({ endpointId: endpoint.id, placement });
              }}
              onDragLeave={() => setReorderOver((cur) => (cur?.endpointId === endpoint.id ? null : cur))}
              onDrop={(e) => {
                if (!onReorder) return;
                const fromDiskId = e.dataTransfer.getData(ENDPOINT_REORDER_MIME);
                if (!fromDiskId) return;
                e.preventDefault();
                e.stopPropagation();
                const placement = reorderOver?.endpointId === endpoint.id ? reorderOver.placement : "before";
                setReorderOver(null);
                onReorder(fromDiskId, endpoint.id, placement);
              }}
              onContextMenu={(e) => {
                e.preventDefault();
                setContextMenu({ x: e.clientX, y: e.clientY, endpointId: endpoint.id });
              }}
              title="Kéo để sắp thứ tự (Nối tiếp), hoặc chuột phải để xem thêm thao tác"
              className={`endpoint-card group relative flex min-h-36 flex-col items-center justify-center gap-1 rounded-md border border-transparent bg-transparent px-3 py-3 text-center ${
                freshEndpointIds.has(endpoint.id) ? "endpoint-settle" : ""
              } ${onReorder ? "cursor-grab active:cursor-grabbing" : ""}`}
            >
              {reorderOver?.endpointId === endpoint.id && reorderOver.placement === "before" && (
                <span data-testid="destination-insertion-before" className="absolute -top-1 left-1 right-1 h-0.5 bg-blue-500" />
              )}
              {reorderOver?.endpointId === endpoint.id && reorderOver.placement === "after" && (
                <span data-testid="destination-insertion-after" className="absolute -bottom-1 left-1 right-1 h-0.5 bg-blue-500" />
              )}
              {onReorder && (
                <span className="absolute left-2 top-2 text-[11px] text-neutral-500" aria-hidden="true">
                  {index + 1}
                </span>
              )}
              <div className="relative shrink-0">
                <DriveIcon
                  removable={disk?.isRemovable}
                  cloud={disk ? isCloudDisk(disk) : false}
                  className="h-14 w-14 text-neutral-300"
                />
                {disk?.isRemovable && (
                  <button
                    type="button"
                    disabled={ejecting[disk.id] || diskIsBusy(disk)}
                    title={ejecting[disk.id] ? "Đang tháo…" : diskIsBusy(disk) ? "Ổ đang được sao chép" : "Tháo"}
                    onClick={() => handleEject(disk)}
                    className="absolute -right-1.5 -top-1.5 flex h-3.5 w-3.5 items-center justify-center rounded-full bg-green-500 text-neutral-950 disabled:opacity-40"
                  >
                    <ArrowUpFromLine className="h-2 w-2" strokeWidth={3} />
                  </button>
                )}
              </div>
              <div className="flex min-w-0 flex-col items-center">
                {editingLabelDiskId === endpoint.id ? (
                  <input
                    autoFocus
                    value={labelDraft}
                    onChange={(e) => setLabelDraft(e.currentTarget.value)}
                    onBlur={() => commitLabelEdit(endpoint)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") commitLabelEdit(endpoint);
                      if (e.key === "Escape") setEditingLabelDiskId(null);
                    }}
                    placeholder="Nhãn…"
                    autoComplete="off"
                    className="w-28 rounded border border-green-500 bg-neutral-950 px-1 py-0.5 text-sm font-medium"
                  />
                ) : (
                  <button
                    type="button"
                    title="Bấm để sửa nhãn"
                    onClick={() => startEditingLabel(endpoint)}
                    className={`max-w-full truncate text-center text-xs font-medium hover:underline ${
                      endpoint.label ? "" : "text-neutral-200"
                    }`}
                  >
                    {endpoint.label ? (
                      <span
                        className={`rounded-full px-2 py-0.5 text-xs ${labelPillClass(endpoint)}`}
                      >
                        {endpoint.label}
                      </span>
                    ) : (
                      displayName
                    )}
                  </button>
                )}
                {disk && (
                  <span className="truncate text-[11px] text-neutral-400">
                    {usageKind === "used"
                      ? formatCapacity(disk.totalBytes)
                      : `${formatCapacity(disk.availableBytes)} còn trống`}
                  </span>
                )}
                {endpoint.path &&
                  (!disk ||
                    endpoint.path.replace(/\\/g, "/").replace(/\/+$/, "") !==
                      disk.mountPoint.replace(/\\/g, "/").replace(/\/+$/, "")) && (
                    <span className="max-w-full truncate text-[11px] text-neutral-500" title={endpoint.path}>
                      {endpoint.path}
                    </span>
                  )}
                {endpoint.selectedPaths && (
                  <span
                    className="text-[11px] text-yellow-500"
                    title={endpoint.selectedPaths.join("\n")}
                  >
                    Chỉ {endpoint.selectedPaths.length} mục đã chọn
                  </span>
                )}
                {endpoint.diskId && ejectError[endpoint.diskId] && (
                  <p className="text-[11px] text-red-400">{ejectError[endpoint.diskId]}</p>
                )}
              </div>
              <IconButton
                aria-label={`Thêm thao tác cho ${displayName}`}
                title="Thêm thao tác"
                icon={<MenuIcon className="h-3.5 w-3.5" />}
                className="opacity-0 focus-visible:opacity-100 group-hover:opacity-100"
                onClick={(e) => {
                  const rect = e.currentTarget.getBoundingClientRect();
                  setContextMenu({ x: rect.right - 200, y: rect.bottom + 4, endpointId: endpoint.id });
                }}
              />
            </li>
          );
        })}
      </ul>

      {contextMenu && contextMenuEndpoint && (
        <DiskContextMenu
          x={contextMenu.x}
          y={contextMenu.y}
          items={buildMenuItems(
            contextMenuEndpoint,
            disks.find((d) => d.id === contextMenuEndpoint.diskId),
          )}
          onClose={() => setContextMenu(null)}
        />
      )}
      {networkDialog && <NetworkDriveDialog mode={networkDialog} onClose={() => setNetworkDialog(null)} />}
    </Panel>
  );
}
