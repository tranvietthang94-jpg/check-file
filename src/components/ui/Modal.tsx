import { useEffect, useRef, type KeyboardEvent, type ReactNode } from "react";
import { Panel } from "./Panel";
import { SectionHeading } from "./SectionHeading";
import { IconButton } from "./IconButton";
import { X } from "../icons";

interface ModalProps {
  open: boolean;
  onClose: () => void;
  title: ReactNode;
  children: ReactNode;
  /** Extra classes for the panel itself, e.g. to widen/narrow it per use case. */
  panelClassName?: string;
}

const FOCUSABLE =
  'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), a[href], [tabindex]:not([tabindex="-1"])';

/** Keeps Tab inside the dialog. An unchecked radio is skipped by Tab anyway,
 * so it can't count as the last stop. */
function trapTab(e: KeyboardEvent<HTMLElement>) {
  if (e.key !== "Tab") return;
  const stops = Array.from(e.currentTarget.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
    (el) => !(el instanceof HTMLInputElement && el.type === "radio" && !el.checked),
  );
  if (stops.length === 0) return;
  const first = stops[0];
  const last = stops[stops.length - 1];
  const active = document.activeElement;
  if (e.shiftKey && (active === first || active === e.currentTarget)) {
    e.preventDefault();
    last.focus();
  } else if (!e.shiftKey && active === last) {
    e.preventDefault();
    first.focus();
  }
}

/** Shared centered-dialog shell (backdrop + close-X header row) -- extracted
 * from `PreferencesModal`'s original inline markup so `TransferLogPanel` and
 * `ReportsPanel` (moved behind the app menu, matching OffShoot's own
 * menu-driven Transfer Logs/Reports windows) can reuse the exact same shell. */
export function Modal({ open, onClose, title, children, panelClassName }: ModalProps) {
  const dialogRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    // Move keyboard focus into the dialog unless a child already took it
    // (autoFocus), and give it back to whatever had it on close.
    if (dialogRef.current?.contains(document.activeElement)) return;
    const opener = document.activeElement as HTMLElement | null;
    dialogRef.current?.focus();
    return () => opener?.focus();
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: globalThis.KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  if (!open) return null;

  return (
    <div
      ref={dialogRef}
      tabIndex={-1}
      className="modal-backdrop outline-none fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-6 backdrop-blur-[2px]"
      role="dialog"
      aria-modal="true"
      aria-label={String(title)}
      onClick={onClose}
      onKeyDown={trapTab}
    >
      <Panel
        className={`modal-panel shadow-2xl shadow-black/50 flex max-h-[85vh] w-full max-w-3xl flex-col overflow-hidden ${panelClassName ?? ""}`}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between border-b border-neutral-800 px-4 py-3">
          <SectionHeading>{title}</SectionHeading>
          <IconButton onClick={onClose} aria-label="Đóng" icon={<X className="h-3.5 w-3.5" />} />
        </div>
        <div className="overflow-y-auto p-4">{children}</div>
      </Panel>
    </div>
  );
}
