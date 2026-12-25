import { create } from "zustand";
import { cancelMediaScan } from "../lib/tauri";
import type { MediaEntry } from "../types/media";

export interface MediaScanState {
  scanId: string;
  folder: string;
  entries: MediaEntry[];
  status: "scanning" | "complete";
  total: number;
}

interface MediaState {
  scans: Record<string, MediaScanState>;
  activeScanId: string | null;
  /** Upsert: like groupsStore, the scan's own events can arrive before the
   * command's return value does (two independent IPC channels), so this
   * can't assume a scan record already exists. */
  startScan: (scanId: string, folder: string) => void;
  addEntry: (scanId: string, entry: MediaEntry) => void;
  completeScan: (scanId: string, total: number) => void;
  setActiveScan: (scanId: string | null) => void;
}

function emptyScan(scanId: string, folder = ""): MediaScanState {
  return { scanId, folder, entries: [], status: "scanning", total: 0 };
}

/** Scans the user has left. The backend may still send a few of their entries. */
const closedScans = new Set<string>();

function closeScan(scan: MediaScanState | undefined) {
  if (!scan || closedScans.has(scan.scanId)) return;
  closedScans.add(scan.scanId);
  if (scan.status === "scanning") cancelMediaScan(scan.scanId).catch(console.error);
}

export const useMediaStore = create<MediaState>((set, get) => ({
  scans: {},
  activeScanId: null,

  startScan: (scanId, folder) => {
    const { activeScanId, scans } = get();
    if (activeScanId && activeScanId !== scanId) closeScan(scans[activeScanId]);
    set((state) => {
      const existing = state.scans[scanId] ?? emptyScan(scanId);
      // Only the open scan is ever shown, and each entry carries a thumbnail,
      // so earlier scans are dropped instead of piling up for the session.
      return {
        scans: { [scanId]: { ...existing, folder } },
        activeScanId: scanId,
      };
    });
  },

  addEntry: (scanId, entry) =>
    set((state) => {
      if (closedScans.has(scanId)) return state;
      const scan = state.scans[scanId] ?? emptyScan(scanId);
      return {
        scans: {
          ...state.scans,
          [scanId]: { ...scan, entries: [...scan.entries, entry] },
        },
      };
    }),

  completeScan: (scanId, total) =>
    set((state) => {
      if (closedScans.has(scanId)) return state;
      const scan = state.scans[scanId] ?? emptyScan(scanId);
      return {
        scans: {
          ...state.scans,
          [scanId]: { ...scan, status: "complete", total },
        },
      };
    }),

  setActiveScan: (scanId) => {
    const { activeScanId, scans } = get();
    if (activeScanId && activeScanId !== scanId) closeScan(scans[activeScanId]);
    set((state) => ({
      activeScanId: scanId,
      scans: scanId && state.scans[scanId] ? { [scanId]: state.scans[scanId] } : {},
    }));
  },
}));
