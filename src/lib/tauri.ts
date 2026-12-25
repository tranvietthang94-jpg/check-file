import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { confirm } from "@tauri-apps/plugin-dialog";
import type { DiskInfo } from "../types/disk";
import type {
  BrokenMediaEventPayload,
  CancelledEventPayload,
  ChecksumAlgorithm,
  CompleteEventPayload,
  ProgressEventPayload,
  ScanEventPayload,
  VerificationMode,
} from "../types/job";
import type { GroupJobAddedEventPayload, TransferGroupMode } from "../types/transferGroup";
import type { MediaScanCompletePayload, MediaScanItemPayload } from "../types/media";
import type { OrganizeSettings } from "../types/organize";
import type { Preset } from "../types/preset";
import type { ReportRequest } from "../types/report";
import type { MhlVerifyReport, RepairPlan } from "../types/mhl";
import type { TransferLogEntry } from "../types/transferLog";
import type { QueueMode } from "../types/queue";

export type ExplorerAction = "setSource" | "setDestination" | "copy" | "paste";

export interface ExplorerSourceSelection {
  commonRoot: string;
  selectedPaths: string[];
}

export interface ExplorerRequest {
  id: string;
  action: ExplorerAction;
  paths: string[];
  sourceSelection?: ExplorerSourceSelection;
  destinationPath?: string;
}

export interface ExplorerErrorPayload {
  id: string;
  message: string;
}

export interface ExplorerIntegrationStatus {
  installed: boolean;
  healthy: boolean;
  matchingCommands: number;
  message: string | null;
}

export interface FinderIntegrationStatus {
  supported: boolean;
  installed: boolean;
  healthy: boolean;
  misplacedApp: boolean;
  executablePath: string;
  expectedWorkflows: number;
  installedWorkflows: number;
  matchingWorkflows: number;
  problems: string[];
  message: string | null;
}

interface FinderIntegrationTestHook {
  status: () => Promise<FinderIntegrationStatus>;
  install: () => Promise<FinderIntegrationStatus>;
  uninstall: () => Promise<FinderIntegrationStatus>;
}

function finderIntegrationTestHook(): FinderIntegrationTestHook | undefined {
  if (typeof window === "undefined") return undefined;
  return (window as Window & {
    __OFFLOADKIT_TEST_FINDER_INTEGRATION__?: FinderIntegrationTestHook;
  }).__OFFLOADKIT_TEST_FINDER_INTEGRATION__;
}

export function explorerIntegrationStatus(): Promise<ExplorerIntegrationStatus> {
  if (!hasTauriRuntime()) return Promise.resolve({ installed: false, healthy: false, matchingCommands: 0, message: null });
  return invoke<ExplorerIntegrationStatus>("explorer_integration_status");
}

export function installExplorerIntegration(): Promise<ExplorerIntegrationStatus> {
  return invoke<ExplorerIntegrationStatus>("install_explorer_integration");
}

export function uninstallExplorerIntegration(): Promise<ExplorerIntegrationStatus> {
  return invoke<ExplorerIntegrationStatus>("uninstall_explorer_integration");
}

export function finderIntegrationStatus(): Promise<FinderIntegrationStatus> {
  if (!hasTauriRuntime()) {
    const hook = finderIntegrationTestHook();
    if (hook) return hook.status();
    return Promise.resolve({
      supported: false,
      installed: false,
      healthy: false,
      misplacedApp: false,
      executablePath: "",
      expectedWorkflows: 0,
      installedWorkflows: 0,
      matchingWorkflows: 0,
      problems: [],
      message: null,
    });
  }
  return invoke<FinderIntegrationStatus>("finder_integration_status");
}

export function installFinderIntegration(): Promise<FinderIntegrationStatus> {
  if (!hasTauriRuntime()) {
    const hook = finderIntegrationTestHook();
    if (hook) return hook.install();
  }
  return invoke<FinderIntegrationStatus>("install_finder_integration");
}

export function uninstallFinderIntegration(): Promise<FinderIntegrationStatus> {
  if (!hasTauriRuntime()) {
    const hook = finderIntegrationTestHook();
    if (hook) return hook.uninstall();
  }
  return invoke<FinderIntegrationStatus>("uninstall_finder_integration");
}

function hasTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

interface WebView2Host {
  postMessageWithAdditionalObjects?: (message: string, objects: ArrayLike<object>) => void;
  addEventListener: (type: "message", listener: (event: MessageEvent) => void) => void;
  removeEventListener: (type: "message", listener: (event: MessageEvent) => void) => void;
}

/** The real paths of files just dropped from Explorer or Finder. The page cannot
 * see them, so on Windows it hands the files to `file_drop.rs`, which replies
 * with their paths; on macOS the backend reads the system's drag pasteboard. */
export function droppedFilePaths(files: FileList): Promise<string[]> {
  const host = (window as Window & { chrome?: { webview?: WebView2Host } }).chrome?.webview;
  if (!host?.postMessageWithAdditionalObjects) return invoke<string[]>("dropped_paths");
  if (files.length === 0) return Promise.resolve([]);
  return new Promise((resolve) => {
    const onMessage = (event: MessageEvent) => {
      if (!event.data?.droppedPaths) return;
      host.removeEventListener("message", onMessage);
      resolve(event.data.droppedPaths);
    };
    host.addEventListener("message", onMessage);
    // Must be a string: Tauri's own handler runs first and fails on anything
    // else, and then ours is never called. It logs a harmless JSON error.
    host.postMessageWithAdditionalObjects?.("dropped-files", files);
  });
}

/** Asks before a destructive action. The dialog plugin replaces `window.confirm`
 * with an async function, so inside Tauri `if (window.confirm(...))` is always true. */
export async function confirmAction(message: string): Promise<boolean> {
  return hasTauriRuntime()
    ? confirm(message, { title: "OffloadKit", kind: "warning" })
    : window.confirm(message);
}

function listenForExplorerEvent<T>(
  eventName: string,
  browserTestEventName: string,
  callback: (payload: T) => void,
): Promise<UnlistenFn> {
  if (hasTauriRuntime()) {
    return listen<T>(eventName, (event) => callback(event.payload));
  }

  const handler = ((event: CustomEvent<T>) => callback(event.detail)) as EventListener;
  window.addEventListener(browserTestEventName, handler);
  return Promise.resolve(() => window.removeEventListener(browserTestEventName, handler));
}

export function onExplorerRequest(
  callback: (request: ExplorerRequest) => void,
): Promise<UnlistenFn> {
  return listenForExplorerEvent("explorer://request", "offloadkit-test:explorer-request", callback);
}

export function onExplorerError(
  callback: (error: ExplorerErrorPayload) => void,
): Promise<UnlistenFn> {
  return listenForExplorerEvent("explorer://error", "offloadkit-test:explorer-error", callback);
}

export function explorerFrontendReady(): Promise<void> {
  if (!hasTauriRuntime()) return Promise.resolve();
  return invoke<void>("explorer_frontend_ready");
}

export function acknowledgeExplorerRequest(requestId: string): Promise<void> {
  if (!hasTauriRuntime()) {
    window.dispatchEvent(new CustomEvent("offloadkit-test:explorer-ack", { detail: requestId }));
    return Promise.resolve();
  }
  return invoke<void>("acknowledge_explorer_request", { requestId });
}

export function listDisks(): Promise<DiskInfo[]> {
  return invoke<DiskInfo[]>("list_disks");
}

/** The stable volume identifier backing `path` right now, or `null` if it can't be determined. */
export function getVolumeSignature(path: string): Promise<string | null> {
  return invoke<string | null>("get_volume_signature", { path });
}

export function onDisksChanged(
  callback: (disks: DiskInfo[]) => void,
): Promise<UnlistenFn> {
  return listen<DiskInfo[]>("disks-changed", (event) => callback(event.payload));
}

export function startTransferGroup(
  source: string,
  selectedPaths: string[] | null,
  destinations: string[],
  mode: TransferGroupMode,
  verificationMode: VerificationMode,
  checksumAlgorithm: ChecksumAlgorithm,
  sourceName: string,
  organize: OrganizeSettings,
  moveAfterTransfer: boolean,
  moveSameVolume: boolean,
  legacyChecksumAlgorithm: ChecksumAlgorithm | null,
  saveLogToDestination: boolean,
  createPerFileMhl: boolean,
): Promise<string> {
  const payload = {
    source,
    selectedPaths,
    destinations,
    mode,
    verificationMode,
    checksumAlgorithm,
    sourceName,
    organize,
    moveAfterTransfer,
    moveSameVolume,
    legacyChecksumAlgorithm,
    saveLogToDestination,
    createPerFileMhl,
  };
  if (!hasTauriRuntime()) {
    const hook = (window as Window & {
      __OFFLOADKIT_TEST_START_TRANSFER__?: (request: typeof payload) => string;
    }).__OFFLOADKIT_TEST_START_TRANSFER__;
    if (hook) return Promise.resolve(hook(payload));
  }
  return invoke<string>("start_transfer_group", { request: payload });
}

export function cancelCopy(jobId: string): Promise<boolean> {
  return invoke<boolean>("cancel_copy", { jobId });
}

export function onTransferGroupJobAdded(
  callback: (payload: GroupJobAddedEventPayload) => void,
): Promise<UnlistenFn> {
  return listen<GroupJobAddedEventPayload>("transfer-group-job-added", (event) =>
    callback(event.payload),
  );
}

export function onCopyScan(
  callback: (payload: ScanEventPayload) => void,
): Promise<UnlistenFn> {
  return listen<ScanEventPayload>("copy-scan", (event) => callback(event.payload));
}

export function onCopyProgress(
  callback: (payload: ProgressEventPayload) => void,
): Promise<UnlistenFn> {
  return listen<ProgressEventPayload>("copy-progress", (event) => callback(event.payload));
}

export function onCopyComplete(
  callback: (payload: CompleteEventPayload) => void,
): Promise<UnlistenFn> {
  return listen<CompleteEventPayload>("copy-complete", (event) => callback(event.payload));
}

export function onCopyCancelled(
  callback: (payload: CancelledEventPayload) => void,
): Promise<UnlistenFn> {
  return listen<CancelledEventPayload>("copy-cancelled", (event) => callback(event.payload));
}

export function onBrokenMediaDetected(
  callback: (payload: BrokenMediaEventPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrokenMediaEventPayload>("copy-broken-media", (event) => callback(event.payload));
}

/** Resolves a pending Broken Media alert: `proceed = true` continues the copy, `false` aborts it. */
export function resolveBrokenMedia(jobId: string, proceed: boolean): Promise<void> {
  return invoke<void>("resolve_broken_media", { jobId, proceed });
}

export function startMediaScan(folder: string): Promise<string> {
  return invoke<string>("start_media_scan", { folder });
}

export function cancelMediaScan(scanId: string): Promise<void> {
  return invoke<void>("cancel_media_scan", { scanId });
}

export function onMediaScanItem(
  callback: (payload: MediaScanItemPayload) => void,
): Promise<UnlistenFn> {
  return listen<MediaScanItemPayload>("media-scan-item", (event) => callback(event.payload));
}

export function onMediaScanComplete(
  callback: (payload: MediaScanCompletePayload) => void,
): Promise<UnlistenFn> {
  return listen<MediaScanCompletePayload>("media-scan-complete", (event) =>
    callback(event.payload),
  );
}

export function savePreset(preset: Preset): Promise<void> {
  return invoke<void>("save_preset", { preset });
}

export function listPresets(): Promise<Preset[]> {
  return invoke<Preset[]>("list_presets");
}

export function deletePreset(name: string): Promise<void> {
  return invoke<void>("delete_preset", { name });
}

export function listTransferLogs(): Promise<TransferLogEntry[]> {
  return invoke<TransferLogEntry[]>("list_transfer_logs");
}

export function ejectDisk(mountPoint: string): Promise<void> {
  return invoke<void>("eject_disk", { mountPoint });
}

export function renameDisk(mountPoint: string, label: string): Promise<void> {
  return invoke<void>("rename_disk", { mountPoint, label });
}

/** Maps a UNC share to a drive letter. No password is sent or stored. */
export function mapNetworkDrive(driveLetter: string, uncPath: string): Promise<void> {
  return invoke<void>("map_network_drive", { driveLetter, uncPath });
}

/** Disconnects a mapped drive letter. The backend rejects the system drive. */
export function disconnectNetworkDrive(driveLetter: string): Promise<void> {
  return invoke<void>("disconnect_network_drive", { driveLetter });
}

export function setPreventSleepEnabled(enabled: boolean): Promise<void> {
  return invoke<void>("set_prevent_sleep", { enabled });
}

export function setQueueMode(mode: QueueMode): Promise<void> {
  return invoke<void>("set_queue_mode", { mode });
}

/** Returns the absolute path of the generated HTML, CSV, PDF, or JSON report. */
export function generateReport(request: ReportRequest): Promise<string> {
  return invoke<string>("generate_report", { request });
}

/** Verifies one .mhl file against the real files on disk, without a transfer. */
export function verifyMhl(path: string): Promise<MhlVerifyReport> {
  return invoke<MhlVerifyReport>("verify_mhl", { path });
}

export function planMhlRepair(
  mhlPath: string,
  relativePath: string,
  candidateRoots: string[],
): Promise<RepairPlan> {
  return invoke<RepairPlan>("plan_mhl_repair", { mhlPath, relativePath, candidateRoots });
}

export function repairMhlEntry(
  mhlPath: string,
  relativePath: string,
  sourceRoot: string,
  approved: boolean,
): Promise<MhlVerifyReport> {
  return invoke<MhlVerifyReport>("repair_mhl_entry", {
    mhlPath,
    relativePath,
    sourceRoot,
    approved,
  });
}

/** Verifies every .mhl file found directly inside `folder`. */
export function verifyMhlsInFolder(folder: string): Promise<MhlVerifyReport[]> {
  return invoke<MhlVerifyReport[]>("verify_mhls_in_folder", { folder });
}
