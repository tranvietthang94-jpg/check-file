import { useState } from "react";
import { Modal } from "./ui/Modal";
import { Button } from "./ui/Button";
import { disconnectNetworkDrive, listDisks, mapNetworkDrive } from "../lib/tauri";
import { useDisksStore } from "../state/disksStore";
import { useTransfersStore } from "../state/transfersStore";

interface NetworkDriveDialogProps {
  mode: "map" | "disconnect";
  onClose: () => void;
}

function driveInUse(root: string): boolean {
  const onDrive = (path: string) => path.replace(/\//g, "\\").toUpperCase().startsWith(root);
  return Object.values(useTransfersStore.getState().jobs).some(
    (job) =>
      (job.status === "queued" || job.status === "copying") &&
      (onDrive(job.sourcePath) || onDrive(job.destinationPath)),
  );
}

/**
 * Maps or disconnects a Windows share. The form never asks for a password:
 * mapping uses the current Windows account and is not saved.
 */
export function NetworkDriveDialog({ mode, onClose }: NetworkDriveDialogProps) {
  const setDisks = useDisksStore((s) => s.setDisks);
  const [letter, setLetter] = useState("");
  const [unc, setUnc] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit() {
    setError(null);
    const root = `${letter.trim().charAt(0).toUpperCase()}:\\`;
    // Windows only refuses while a file is open, which is not the case between
    // two files or for a job still waiting in the queue.
    if (mode === "disconnect" && driveInUse(root)) {
      setError(`Ổ ${root} đang có lượt truyền. Hãy chờ xong hoặc hủy lượt truyền rồi mới ngắt.`);
      return;
    }
    setBusy(true);
    try {
      if (mode === "map") {
        await mapNetworkDrive(letter.trim(), unc.trim());
      } else {
        await disconnectNetworkDrive(letter.trim());
      }
      setDisks(await listDisks());
      onClose();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal
      open
      onClose={onClose}
      title={mode === "map" ? "Ánh xạ ổ mạng" : "Ngắt ổ mạng"}
      panelClassName="max-w-md"
    >
      <form
        className="flex flex-col gap-3 text-xs"
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
        <label className="flex flex-col gap-1">
          <span className="text-[11px] uppercase tracking-wide text-neutral-500">Ký tự ổ đĩa</span>
          <input
            value={letter}
            onChange={(event) => setLetter(event.currentTarget.value)}
            placeholder="Z"
            maxLength={2}
            autoComplete="off"
            className="w-20 rounded border border-neutral-700 bg-neutral-950 px-2 py-1"
          />
        </label>
        {mode === "map" && (
          <label className="flex flex-col gap-1">
            <span className="text-[11px] uppercase tracking-wide text-neutral-500">
              Đường dẫn UNC
            </span>
            <input
              value={unc}
              onChange={(event) => setUnc(event.currentTarget.value)}
              placeholder="\\máy\thư-mục"
              autoComplete="off"
              className="rounded border border-neutral-700 bg-neutral-950 px-2 py-1 font-mono"
            />
          </label>
        )}
        <p className="text-[11px] text-neutral-500">
          {mode === "map"
            ? "Dùng tài khoản Windows hiện tại. Mật khẩu không được hỏi và không được lưu. Ổ hệ thống bị từ chối."
            : "Ngắt kết nối chỉ chạy sau khi bấm xác nhận. Ổ hệ thống bị từ chối."}
        </p>
        {error && <p className="text-[11px] text-red-400">{error}</p>}
        <div className="flex justify-end gap-2">
          <Button type="button" variant="ghost" onClick={onClose}>
            Hủy
          </Button>
          <Button type="submit" variant="secondary" disabled={busy || letter.trim() === ""}>
            {busy ? "Đang thực hiện…" : mode === "map" ? "Ánh xạ" : "Ngắt kết nối"}
          </Button>
        </div>
      </form>
    </Modal>
  );
}
