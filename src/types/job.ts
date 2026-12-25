import type { OrganizeSettings } from "./organize";

export type JobStatus = "queued" | "copying" | "complete" | "cancelled";

export type VerificationMode = "transfer" | "source" | "sourceAndDestination";
export type ChecksumAlgorithm = "xxh64" | "xxh3" | "xxh128" | "md5" | "sha1" | "c4";

export interface FailedFile {
  path: string;
  message: string;
}

export interface VerifiedFile {
  path: string;
  checksum: string;
  algorithm: ChecksumAlgorithm;
  /** OffShoot's "Also generate legacy checksums" -- a second hash computed
   * alongside the primary one, for interop with tooling expecting an older
   * algorithm. Absent unless that Preferences > Transfers setting is on. */
  legacyChecksum?: string;
  legacyAlgorithm?: ChecksumAlgorithm;
}

export interface SkippedFile {
  path: string;
}

export interface RenamedFile {
  originalPath: string;
  renamedTo: string;
}

export interface TransferJob {
  id: string;
  groupId: string;
  /** 1 = copies from the original source. 2 = relayed from a cascade's primary destination. */
  hop: 1 | 2;
  sourceLabel: string;
  destinationLabel: string;
  sourcePath: string;
  selectedPaths?: string[];
  destinationPath: string;
  verificationMode: VerificationMode;
  checksumAlgorithm: ChecksumAlgorithm;
  /** The source name and Organize settings this job was started with, sent
   * back unchanged on Resume. Absent when the backend did not report them. */
  sourceName?: string;
  organize?: OrganizeSettings;
  status: JobStatus;
  currentFile: string;
  bytesCopied: number;
  totalBytes: number;
  filesCopied: number;
  totalFiles: number;
  bytesPerSec: number;
  failedFiles: FailedFile[];
  verifiedFiles: VerifiedFile[];
  skippedFiles: SkippedFile[];
  renamedFiles: RenamedFile[];
  deletedSourceFiles: string[];
  moveDeleteFailed: FailedFile[];
  brokenMediaFiles: string[];
  /** OffShoot's "Missing Files Detection" -- destination-relative paths a
   * final post-transfer presence sweep couldn't find on disk. */
  missingFiles: string[];
  /** Non-null while a Broken Media alert is awaiting Continue/Cancel from the user. */
  pendingBrokenMedia: string[] | null;
  /** The source's volume identifier recorded when this job started (see Source Index). */
  sourceVolumeSignature: string | null;
  /** Non-null when Resume, Cancel or a Broken Media answer was refused or failed. */
  actionError: string | null;
  /** True once Resume started a replacement job, so it can't be started twice. */
  resumed?: boolean;
}

export interface ScanEventPayload {
  jobId: string;
  totalFiles: number;
  totalBytes: number;
}

export interface ProgressEventPayload {
  jobId: string;
  currentFile: string;
  bytesCopied: number;
  totalBytes: number;
  filesCopied: number;
  totalFiles: number;
  bytesPerSec: number;
}

export interface CompleteEventPayload {
  jobId: string;
  filesCopied: number;
  bytesCopied: number;
  failedFiles: FailedFile[];
  verifiedFiles: VerifiedFile[];
  skippedFiles: SkippedFile[];
  renamedFiles: RenamedFile[];
  deletedSourceFiles: string[];
  moveDeleteFailed: FailedFile[];
  brokenMediaFiles: string[];
  missingFiles: string[];
}

export interface CancelledEventPayload {
  jobId: string;
}

export interface BrokenMediaEventPayload {
  jobId: string;
  files: string[];
}
