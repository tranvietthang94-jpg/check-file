interface DriveIconProps {
  removable?: boolean;
  cloud?: boolean;
  className?: string;
}

/** Cloud, phone, and network disks use the cloud glyph instead of a drive
 * outline. A mapped drive has a letter as mount point and its share as name. */
export function isCloudDisk(disk: { name: string; fileSystem: string; mountPoint: string }): boolean {
  return (
    disk.fileSystem === "Cloud" ||
    disk.fileSystem === "MTP" ||
    disk.mountPoint.startsWith("\\\\") ||
    disk.name.startsWith("\\\\")
  );
}

/**
 * Outline glyphs for a memory card, a fixed disk, or a network/cloud volume.
 * Drawn for this app -- not a copy of another product's icon set.
 */
export function DriveIcon({ removable, cloud, className }: DriveIconProps) {
  if (cloud) {
    return (
      <svg
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
        className={className}
        aria-hidden="true"
      >
        <path d="M7.2 17.5h9.6a3.4 3.4 0 0 0 .5-6.8 4.8 4.8 0 0 0-9.2-1.3 3.1 3.1 0 0 0-.9 8.1Z" />
      </svg>
    );
  }

  if (removable) {
    return (
      <svg
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
        className={className}
        aria-hidden="true"
      >
        <path d="M7.5 3.5h6l4 4v12a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1v-15a1 1 0 0 1 1-1Z" />
        <path d="M13.5 3.5v4h4" />
        <path d="M9.5 13h5" />
        <path d="M9.5 16.5h5" />
      </svg>
    );
  }

  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      className={className}
      aria-hidden="true"
    >
      <rect x="3" y="6" width="18" height="12" rx="2.5" />
      <circle cx="7.5" cy="12" r="1" fill="currentColor" stroke="none" />
      <path d="M11.5 12h6.5" />
    </svg>
  );
}
