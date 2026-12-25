import { expect, test, type Page } from "@playwright/test";
import { callsTo, emit, installTauriMock, setReply } from "./tauri-mock";

const ORGANIZE = {
  renameTemplate: null,
  folderTemplate: "{Source Name}",
  counterPadding: 3,
  selectiveCopy: { mode: "exclude", patterns: [] },
  bundleIgnore: null,
  ignoreEmptyFolders: true,
  flatten: false,
  contentDateExcludedExtensions: [],
  dateOverride: { mode: "automatic", manualDate: null, rolloverAt4am: false },
  elements: [],
  autoLabel: { enabled: false, template: "{Source Name}_{Counter}", startCounter: 1, counterPadding: 3 },
  skipModificationDateCheck: false,
  autoContinueOnBrokenMedia: false,
  forceUnderscores: false,
};

function jobAdded(overrides: Record<string, unknown> = {}) {
  return {
    groupId: "g1",
    jobId: "j1",
    source: "D:\\",
    destination: "E:\\",
    hop: 1,
    sourceVolumeSignature: null,
    verificationMode: "source",
    checksumAlgorithm: "md5",
    sourceName: "A001",
    organize: ORGANIZE,
    ...overrides,
  };
}

function jobComplete(overrides: Record<string, unknown> = {}) {
  return {
    jobId: "j1",
    filesCopied: 1,
    bytesCopied: 100,
    failedFiles: [],
    verifiedFiles: [],
    skippedFiles: [],
    renamedFiles: [],
    deletedSourceFiles: [],
    moveDeleteFailed: [],
    brokenMediaFiles: [],
    missingFiles: [],
    ...overrides,
  };
}

async function openDisks(page: Page, replies: Record<string, unknown> = {}) {
  await installTauriMock(page, replies);
  await page.goto("/?referenceFixture=disks");
  await page.getByTestId("disks-shell").waitFor();
}

function endpoints(page: Page) {
  return page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    const { sources, destinations } = useDisksStore.getState();
    return { sources, destinations };
  });
}

/** Runs disk-store actions by name, e.g. `["addSource", "D:"]`. */
function disksStore(page: Page, ...actions: unknown[][]) {
  return page.evaluate(async (list) => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    for (const [name, ...args] of list) {
      const store = useDisksStore.getState() as unknown as Record<string, (...a: unknown[]) => void>;
      store[name as string](...args);
    }
  }, actions);
}

const viewTransfers = (page: Page) =>
  page.getByRole("button", { name: "Truyền tải", exact: true }).click();

test("a job row shows, and Resume repeats, what the job ran with instead of the current settings", async ({ page }) => {
  await openDisks(page, { start_transfer_group: "g2" });
  // Current settings: Source & Destination, xxh64, no folder template.
  await emit(page, "transfer-group-job-added", jobAdded());
  await emit(
    page,
    "copy-complete",
    jobComplete({
      verifiedFiles: [{ path: "a.mov", checksum: "1", algorithm: "md5" }],
      failedFiles: [{ path: "b.mov", message: "đọc lỗi" }],
    }),
  );
  await viewTransfers(page);
  const row = page.getByTestId("transfer-job-row");
  await expect(row).toContainText("1 tệp đã băm (MD5)");
  await expect(row).not.toContainText("nguồn = đích");

  const resume = row.getByRole("button", { name: "Tiếp tục" });
  await resume.dblclick({ force: true });
  await expect(resume).toBeDisabled();
  const calls = await callsTo(page, "start_transfer_group");
  expect(calls).toHaveLength(1);
  expect(calls[0].request).toMatchObject({
    source: "D:\\",
    destinations: ["E:\\"],
    verificationMode: "source",
    checksumAlgorithm: "md5",
    sourceName: "A001",
    organize: ORGANIZE,
    moveAfterTransfer: false,
  });
});

test("a relay that never started resumes from the card with the row's own values", async ({ page }) => {
  await openDisks(page, { start_transfer_group: "g2" });
  await emit(page, "transfer-group-job-added", jobAdded({ hop: 2, destination: "F:\\" }));
  await emit(page, "copy-cancelled", { jobId: "j1" });
  await viewTransfers(page);
  await page.getByTestId("transfer-job-row").getByRole("button", { name: "Tiếp tục" }).click();
  await expect.poll(() => callsTo(page, "start_transfer_group")).toHaveLength(1);
  const [{ request }] = await callsTo(page, "start_transfer_group");
  expect(request).toMatchObject({ source: "D:\\", destinations: ["F:\\"], sourceName: "A001", organize: ORGANIZE });
});

test("a Resume that cannot start says why and can be tried again", async ({ page }) => {
  await openDisks(page, { start_transfer_group: { __error: "không tìm thấy thẻ" } });
  await emit(page, "transfer-group-job-added", jobAdded());
  await emit(page, "copy-cancelled", { jobId: "j1" });
  await viewTransfers(page);
  const row = page.getByTestId("transfer-job-row");
  await row.getByRole("button", { name: "Tiếp tục" }).click();
  await expect(row).toContainText("Không tiếp tục được: không tìm thấy thẻ");
  await expect(row.getByRole("button", { name: "Tiếp tục" })).toBeEnabled();
});

test("a failed Cancel is shown on the row", async ({ page }) => {
  await openDisks(page, { cancel_copy: { __error: "mất kết nối" } });
  await emit(page, "transfer-group-job-added", jobAdded());
  await viewTransfers(page);
  await page.getByTestId("transfer-job-row").getByRole("button", { name: "Hủy" }).click();
  await expect(page.getByTestId("transfer-job-row")).toContainText("Không hủy được: mất kết nối");
});

test("one invalid Source starts nothing, and a running pair cannot be started twice", async ({ page }) => {
  await openDisks(page, { start_transfer_group: "g1" });
  await disksStore(page, ["addSource", "D:"], ["addSourcePath", "E:\\Backup"]);
  const add = page.getByTestId("add-transfers-bar").getByRole("button", { name: /Thêm \d+ lượt truyền/ });
  await add.click();
  const dialog = page.getByRole("dialog", { name: "Không thể bắt đầu lượt truyền" });
  await expect(dialog).toContainText("chồng lấn đường dẫn");
  expect(await callsTo(page, "start_transfer_group")).toHaveLength(0);

  await page.keyboard.press("Escape");
  await disksStore(page, ["removeSource", "path:e:\\backup"]);
  await add.click();
  await expect.poll(() => callsTo(page, "start_transfer_group")).toHaveLength(1);
  await emit(page, "transfer-group-job-added", jobAdded());
  await add.click();
  await expect(dialog).toContainText("đang được truyền tới Đích này rồi");
  expect(await callsTo(page, "start_transfer_group")).toHaveLength(1);
});

test("a recent folder on another disk moves the endpoint to that disk and never doubles a Destination", async ({ page }) => {
  await page.addInitScript(() =>
    localStorage.setItem(
      "offloadkit-recents-v1",
      JSON.stringify({ state: { recentSources: [], recentDestinations: ["D:\\Backup"] }, version: 0 }),
    ),
  );
  await openDisks(page);
  for (const disk of ["TEMP SSD", "Local Disk I"]) {
    await page.getByTestId("available-disk-card").filter({ hasText: disk }).click({ button: "right" });
    await page.getByRole("menuitem", { name: "Thư mục Đích" }).hover();
    await page.getByRole("menuitem", { name: "D:\\Backup" }).click();
  }
  const { destinations } = await endpoints(page);
  expect(destinations.map((d) => [d.id, d.diskId, d.path])).toEqual([
    ["E:", "E:", "E:\\"],
    ["path:d:\\backup", "D:", "D:\\Backup"],
  ]);

  // Two cards forced onto one folder are still refused at the start.
  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    const [first] = useDisksStore.getState().destinations;
    useDisksStore.setState({ destinations: [first, { ...first, id: "copy", path: "e:/" }] });
    useDisksStore.getState().addSource("F:");
  });
  await page.getByTestId("add-transfers-bar").getByRole("button", { name: /Thêm/ }).click();
  await expect(page.getByRole("dialog")).toContainText("Hai Đích đang trỏ tới cùng một thư mục");
  expect(await callsTo(page, "start_transfer_group")).toHaveLength(0);
});

test("a whole folder replaces a selection inside it, and a selection says how much it holds", async ({ page }) => {
  await openDisks(page);
  const card = page.getByTestId("source-endpoint-card");
  for (const action of [
    ["addSourcePath", "D:\\DCIM"],
    ["addSourcePath", "D:\\"],
    ["addSource", "D:"],
    ["setSourcePath", "", "D:\\DCIM"],
  ]) {
    await disksStore(page, ["setEndpoints", [], []], ["addSourceSelection", "D:\\DCIM", ["D:\\DCIM\\A001.mov"]]);
    await expect(card).toContainText("Chỉ 1 mục đã chọn");
    if (action[0] === "setSourcePath") action[1] = (await endpoints(page)).sources[0].id;
    await disksStore(page, action);
    const { sources } = await endpoints(page);
    expect(sources, action[0]).toHaveLength(1);
    expect(sources[0].selectedPaths, action[0]).toBeUndefined();
    await expect(card).not.toContainText("mục đã chọn");
  }
});

test("the + picker takes the closest disk and accepts a network folder", async ({ page }) => {
  await openDisks(page, { "plugin:dialog|open": "C:\\Users\\Rin\\OneDrive\\Footage" });
  await page.getByRole("button", { name: "Thêm Nguồn" }).click();
  await expect.poll(async () => (await endpoints(page)).sources[0]?.diskId).toBe("onedrive");

  await disksStore(page, ["setEndpoints", [], []]);
  await setReply(page, "plugin:dialog|open", "\\\\nas\\media\\Day 1");
  await page.getByRole("button", { name: "Thêm Đích" }).click();
  await expect(page.getByTestId("destination-endpoint-card")).toContainText("\\\\nas\\media\\Day 1");
});

test("a mapped drive is not offered a rename, and one in use is not disconnected", async ({ page }) => {
  const share = {
    id: "Z:", name: "\\\\nas\\media", mountPoint: "Z:\\", totalBytes: 1, availableBytes: 1, isRemovable: false, fileSystem: "NTFS",
  };
  await openDisks(page, { list_disks: [share] });
  await disksStore(page, ["setDisks", [share]]);
  const card = page.getByTestId("available-disk-card");
  await card.click({ button: "right" });
  await expect(page.getByRole("menuitem", { name: "Ẩn", exact: true })).toBeVisible();
  await expect(page.getByRole("menuitem", { name: /Đổi tên/ })).toHaveCount(0);

  await emit(page, "transfer-group-job-added", jobAdded({ destination: "Z:\\Day 1" }));
  await page.getByRole("menuitem", { name: "Ngắt ổ mạng…" }).click();
  await page.getByPlaceholder("Z").fill("z:");
  const disconnect = page.getByRole("button", { name: "Ngắt kết nối" });
  await disconnect.click();
  await expect(page.getByRole("dialog")).toContainText("đang có lượt truyền");
  expect(await callsTo(page, "disconnect_network_drive")).toHaveLength(0);

  await emit(page, "copy-cancelled", { jobId: "j1" });
  await disconnect.click();
  await expect.poll(() => callsTo(page, "disconnect_network_drive")).toHaveLength(1);
});

test("Organize preferences send whole bytes and refuse an Element named like a built-in token", async ({ page }) => {
  await openDisks(page, { list_presets: [] });
  await page.keyboard.press("Control+3");
  await page.getByLabel("Bỏ qua thư mục gói (bundle)").check();
  await page.getByPlaceholder("Tên thư mục (vd: PRIVATE)").fill("PRIVATE");
  await page.getByTitle("Kích thước tối đa (MB)").fill("0.3");
  const organize = () =>
    page.evaluate(async () => {
      const { useOrganizeStore } = await import("/src/state/organizeStore.ts");
      const { bundleIgnore, elements } = useOrganizeStore.getState();
      return { bundleIgnore, elements };
    });
  expect((await organize()).bundleIgnore?.maxSizeBytes).toBe(314573);

  const name = page.getByPlaceholder("Tên thành phần mới (vd: Location)…");
  await name.fill("Reel");
  await name.press("Enter");
  await expect(page.getByRole("alert")).toContainText("{Reel} là token có sẵn");
  expect((await organize()).elements).toEqual([]);
});

test("rename and label editors opened from the disk menu stay open and focused", async ({ page }) => {
  await openDisks(page);
  const card = page.getByTestId("available-disk-card").first();
  for (const item of ["Đổi tên KHANH VAN", "Thêm nhãn…"]) {
    await card.click({ button: "right" });
    await page.getByRole("menuitem", { name: item }).click();
    await page.waitForTimeout(100);
    const input = card.locator("input");
    await expect(input).toBeFocused();
    await input.press("Escape");
    await expect(input).toHaveCount(0);
  }
});

test("the relay line shows only while a relay is really coming", async ({ page }) => {
  await openDisks(page);
  await page.evaluate(async () => {
    const { useGroupsStore } = await import("/src/state/groupsStore.ts");
    useGroupsStore.getState().setGroupMeta("g1", "cascade", "A001", ["DATA", "BACKUP"]);
    useGroupsStore.getState().setGroupMeta("g2", "cascade", "B001", ["DATA", "BACKUP"]);
  });
  await emit(page, "transfer-group-job-added", jobAdded());
  await emit(page, "copy-complete", jobComplete());
  await viewTransfers(page);
  await expect(page.getByText("Đang chờ chuyển tiếp…")).toHaveCount(1);
  await emit(page, "transfer-group-job-added", jobAdded({ groupId: "g2", jobId: "j2" }));
  await emit(page, "copy-complete", jobComplete({ jobId: "j2", failedFiles: [{ path: "a", message: "x" }] }));
  await expect(page.getByText("1 tệp thất bại")).toBeVisible();
  await expect(page.getByText("Đang chờ chuyển tiếp…")).toHaveCount(1);
});

test("the reload guard blocks reload keys and the native menu, except in text fields", async ({ page }) => {
  await openDisks(page);
  const prevented = await page.evaluate(async () => {
    const { blockBrowserReload } = await import("/src/lib/browserGuards.ts");
    const input = document.body.appendChild(document.createElement("input"));
    const undo = blockBrowserReload();
    const key = (init: KeyboardEventInit) =>
      !document.body.dispatchEvent(new KeyboardEvent("keydown", { ...init, bubbles: true, cancelable: true }));
    const menu = (target: Element) =>
      !target.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true }));
    const result = {
      f5: key({ key: "F5" }),
      ctrlR: key({ key: "r", ctrlKey: true }),
      cmdR: key({ key: "r", metaKey: true }),
      plainR: key({ key: "r" }),
      heading: menu(document.querySelector("h1")!),
      input: menu(input),
    };
    undo();
    return { ...result, undone: key({ key: "F5" }) };
  });
  expect(prevented).toEqual({
    f5: true, ctrlR: true, cmdR: true, plainR: false, heading: true, input: false, undone: false,
  });
});

test("an earlier, slower verify never overwrites the newer one", async ({ page }) => {
  await openDisks(page);
  const result = await page.evaluate(async () => {
    const { useMhlVerifyStore } = await import("/src/state/mhlVerifyStore.ts");
    const internals = (window as unknown as {
      __TAURI_INTERNALS__: { invoke: (cmd: string, args: { folder: string }) => Promise<unknown> };
    }).__TAURI_INTERNALS__;
    internals.invoke = (_cmd, { folder }) =>
      new Promise((resolve) =>
        setTimeout(() => resolve([{ mhlPath: `${folder}\\x.mhl`, results: [] }]), folder === "slow" ? 120 : 10),
      );
    const { runVerify } = useMhlVerifyStore.getState();
    await Promise.all([runVerify("slow", "folder"), runVerify("fast", "folder")]);
    const { path, reports, busy } = useMhlVerifyStore.getState();
    return { path, reported: reports?.[0].mhlPath, busy };
  });
  expect(result).toEqual({ path: "fast", reported: "fast\\x.mhl", busy: false });
});

test("auto labels survive a click without typing, skip hand-typed numbers and follow Elements", async ({ page }) => {
  await openDisks(page);
  await page.evaluate(async () => {
    const { useOrganizeStore } = await import("/src/state/organizeStore.ts");
    const store = useOrganizeStore.getState();
    store.setAutoLabelTemplate("CAM_{Counter}");
    store.setAutoLabelEnabled(true);
  });
  await disksStore(page, ["addSource", "D:"], ["addSource", "F:"], ["addSource", "G:"]);
  const labels = async () => (await endpoints(page)).sources.map((s) => [s.label, s.isAutoLabel]);
  const cards = page.getByTestId("source-endpoint-card");

  await cards.nth(1).getByTitle("Bấm để sửa nhãn").click();
  await cards.nth(1).getByPlaceholder("Nhãn…").press("Enter");
  expect(await labels()).toEqual([["CAM_001", true], ["CAM_002", true], ["CAM_003", true]]);

  await disksStore(page, ["setSourceLabel", "F:", "CAM_002"]);
  expect(await labels()).toEqual([["CAM_001", true], ["CAM_002", false], ["CAM_003", true]]);

  await page.evaluate(async () => {
    const { useOrganizeStore } = await import("/src/state/organizeStore.ts");
    const store = useOrganizeStore.getState();
    store.addElement("Location");
    store.setAutoLabelTemplate("{Location}_{Counter}");
    store.setElementValue("Location", "HCM");
  });
  expect((await labels())[0]).toEqual(["HCM_001", true]);
});

test("a drop without readable paths points to what works, and macOS file URLs stay POSIX", async ({ page }) => {
  await openDisks(page, { dropped_paths: { __error: "no local file URLs" } });
  await page.getByTestId("sources-drop-zone").evaluate((target) => {
    const transfer = new DataTransfer();
    transfer.items.add(new File(["x"], "A001.mov"));
    target.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: transfer }));
  });
  await expect(page.getByTestId("explorer-drop-message")).toContainText("Hãy dùng nút “+”");

  const plans = await page.evaluate(async () => {
    const { planExplorerDrop } = await import("/src/lib/explorerDrop.ts");
    const plan = (uris: string[]) => {
      const transfer = new DataTransfer();
      transfer.setData("text/uri-list", uris.join("\r\n"));
      return planExplorerDrop("source", transfer);
    };
    return Promise.all([
      plan(["file:///Volumes/CARD%20A/DCIM"]),
      plan(["file:///Volumes/CARD/a.mov", "file://localhost/Volumes/CARD/b.mov"]),
      plan(["file://nas/media/Day%201"]),
      plan(["file:///F:/Footage"]),
    ]);
  });
  expect(plans).toEqual([
    { kind: "source-path", path: "/Volumes/CARD A/DCIM" },
    { kind: "source-selection", root: "/Volumes/CARD", paths: ["/Volumes/CARD/a.mov", "/Volumes/CARD/b.mov"] },
    { kind: "source-path", path: "\\\\nas\\media\\Day 1" },
    { kind: "source-path", path: "F:\\Footage" },
  ]);
});

/** Drops one real file; `kind` is what the browser reports it as. */
function dropFile(page: Page, testId: string, kind: "file" | "folder") {
  return page.getByTestId(testId).evaluate((target, isFile) => {
    const transfer = new DataTransfer();
    transfer.items.add(new File(["x"], "A001"));
    DataTransferItem.prototype.webkitGetAsEntry = () =>
      ({ isFile, isDirectory: !isFile }) as FileSystemEntry;
    target.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: transfer }));
  }, kind === "file");
}

test("files dropped from Finder use the paths the backend reads", async ({ page }) => {
  await openDisks(page, { dropped_paths: ["/Volumes/CARD/DCIM"] });
  await dropFile(page, "sources-drop-zone", "folder");
  await expect.poll(async () => (await endpoints(page)).sources).toMatchObject([{ path: "/Volumes/CARD/DCIM" }]);

  // One loose file is a selection in its folder, not a source folder itself.
  await setReply(page, "dropped_paths", ["/Volumes/CARD/clip.mov"]);
  await dropFile(page, "sources-drop-zone", "file");
  await expect
    .poll(async () => (await endpoints(page)).sources[1])
    .toMatchObject({ path: "/Volumes/CARD", selectedPaths: ["/Volumes/CARD/clip.mov"] });

  await dropFile(page, "destinations-drop-zone", "file");
  await expect(page.getByTestId("explorer-drop-message")).toContainText("Đích phải là một thư mục");
});

test("files dropped from Explorer are handed to WebView2 for their paths", async ({ page }) => {
  await page.addInitScript(() => {
    const host = Object.assign(new EventTarget(), {
      postMessageWithAdditionalObjects: (message: unknown, files: FileList) => {
        // The backend never sees a message that is not a string.
        if (typeof message !== "string") return;
        const droppedPaths = files.length === 1 ? ["D:\\", "E:\\"] : [];
        host.dispatchEvent(new MessageEvent("message", { data: { droppedPaths } }));
      },
    });
    Object.defineProperty(window, "chrome", { value: { webview: host } });
  });
  await openDisks(page);
  await dropFile(page, "sources-drop-zone", "folder");
  // Two whole cards become one Source each.
  await expect.poll(async () => (await endpoints(page)).sources.map((s) => s.diskId)).toEqual(["D:", "E:"]);
  expect(await callsTo(page, "dropped_paths")).toHaveLength(0);
});

test("a file dropped outside the drop zones never opens in place of the app", async ({ page }) => {
  await openDisks(page);
  const blocked = await page.evaluate(() =>
    ["dragover", "drop"].map((type) => {
      const transfer = new DataTransfer();
      transfer.items.add(new File(["x"], "A001.mov"));
      return !document.body.dispatchEvent(
        new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer: transfer }),
      );
    }),
  );
  expect(blocked).toEqual([true, true]);
});

test("deleting a preset asks first and shows why it failed", async ({ page }) => {
  await openDisks(page, {
    list_presets: [{ name: "A-Cam", verificationMode: "source", checksumAlgorithm: "md5", organize: ORGANIZE }],
    delete_preset: { __error: "tệp đang bị khóa" },
    "plugin:dialog|message": "Cancel",
  });
  await page.keyboard.press("Control+3");
  const remove = page.getByRole("button", { name: "Xóa", exact: true });
  await remove.click();
  await expect.poll(() => callsTo(page, "plugin:dialog|message")).toHaveLength(1);
  await expect(remove).toBeEnabled();
  expect(await callsTo(page, "delete_preset")).toHaveLength(0);

  await setReply(page, "plugin:dialog|message", "Ok");
  await remove.click();
  await expect(page.getByText("tệp đang bị khóa")).toBeVisible();
});

test("a repair runs only after the confirmation is accepted", async ({ page }) => {
  await openDisks(page, { "plugin:dialog|message": "Cancel" });
  await page.evaluate(async () => {
    const { useMhlVerifyStore } = await import("/src/state/mhlVerifyStore.ts");
    useMhlVerifyStore.setState({
      repairPlan: {
        mhlPath: "D:\\x.mhl",
        relativePath: "clip.mov",
        expectedChecksum: "1",
        algorithm: "md5",
        candidates: [{ root: "F:\\", path: "F:\\clip.mov", checksum: "1", algorithm: "md5" }],
      },
      selectedCandidateRoot: "F:\\",
    });
  });
  await viewTransfers(page);
  const repair = page.getByRole("button", { name: "Xác nhận sửa" });
  await repair.click();
  await expect.poll(() => callsTo(page, "plugin:dialog|message")).toHaveLength(1);
  await page.waitForTimeout(100);
  expect(await callsTo(page, "repair_mhl_entry")).toHaveLength(0);

  await setReply(page, "plugin:dialog|message", "Ok");
  await setReply(page, "repair_mhl_entry", { mhlPath: "D:\\x.mhl", results: [] });
  await repair.click();
  await expect.poll(() => callsTo(page, "repair_mhl_entry")).toHaveLength(1);
});

test("broken media, undeleted sources and unreadable MHLs never look clean", async ({ page }) => {
  await openDisks(page, {
    list_transfer_logs: [
      {
        jobId: "j1", sourceName: "A001", source: "D:\\", destination: "E:\\", verificationMode: "source",
        checksumAlgorithm: "md5", startedAt: "", finishedAt: "", filesCopied: 1, bytesCopied: 1,
        failedFiles: [], verifiedFiles: [], skippedFiles: [], renamedFiles: [], deletedSourceFiles: [],
        moveDeleteFailed: [], brokenMediaFiles: ["empty.mov"], missingFiles: [], mhlPath: null, cancelled: false,
      },
    ],
  });
  await page.evaluate(() => {
    const titles: string[] = [];
    class FakeNotification {
      static permission = "granted";
      constructor(title: string) {
        titles.push(title);
      }
    }
    Object.assign(window, { Notification: FakeNotification, __NOTIFICATIONS__: titles });
  });
  await emit(page, "transfer-group-job-added", jobAdded());
  await emit(page, "copy-complete", jobComplete({ moveDeleteFailed: [{ path: "a.mov", message: "bị khóa" }] }));
  await expect
    .poll(() => page.evaluate(() => (window as unknown as { __NOTIFICATIONS__: string[] }).__NOTIFICATIONS__))
    .toEqual(["Lượt truyền hoàn tất nhưng có cảnh báo"]);
  await viewTransfers(page);
  await expect(page.getByTestId("transfer-job-row").getByText("Hoàn tất").last()).toHaveClass(/orange/);

  await page.evaluate(async () => {
    const { useMhlVerifyStore } = await import("/src/state/mhlVerifyStore.ts");
    useMhlVerifyStore.setState({
      reports: [
        { mhlPath: "D:\\bad.mhl", results: [], error: "XML hỏng" },
        { mhlPath: "D:\\ok.mhl", results: [{ relativePath: "a.mov", status: "unreadable" }], error: null },
      ],
    });
  });
  await expect(page.getByText("Không đọc được MHL")).toBeVisible();
  await expect(page.getByText("XML hỏng")).toBeVisible();
  await expect(page.getByText("1 vấn đề")).toBeVisible();
  await expect(page.getByText("Không đọc được", { exact: true })).toBeVisible();

  await page.keyboard.press("Control+l");
  await expect(page.getByRole("dialog")).toContainText("1 tệp hỏng (0 byte) ở nguồn");
});

test("closing the clip browser cancels the scan and ignores its late entries", async ({ page }) => {
  await openDisks(page, { start_media_scan: "scan-1" });
  await disksStore(page, ["addSource", "D:"]);
  await page.getByTestId("source-endpoint-card").click({ button: "right" });
  await page.getByRole("menuitem", { name: "Xem clip" }).click();
  await page.getByText("Duyệt Nguồn").waitFor();
  await page.getByRole("button", { name: "Đóng" }).click();
  await expect.poll(() => callsTo(page, "cancel_media_scan")).toEqual([{ scanId: "scan-1" }]);
  await emit(page, "media-scan-item", {
    scanId: "scan-1",
    entry: { path: "a.mov", size: 1, kind: "video", metadata: null, thumbnailBase64: null },
  });
  const scans = await page.evaluate(async () => {
    const { useMediaStore } = await import("/src/state/mediaStore.ts");
    return Object.keys(useMediaStore.getState().scans);
  });
  expect(scans).toEqual([]);
});

test("a busy disk cannot be renamed, and hiding ends when the disk leaves", async ({ page }) => {
  await openDisks(page);
  await emit(page, "transfer-group-job-added", jobAdded());
  const card = page.getByTestId("available-disk-card").filter({ hasText: "KHANH VAN" });
  await card.click({ button: "right" });
  await expect(page.getByRole("menuitem", { name: "Đổi tên KHANH VAN" })).toBeDisabled();
  await page.getByRole("menuitem", { name: "Ẩn", exact: true }).click();
  await expect(card).toHaveCount(0);

  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    const all = useDisksStore.getState().disks;
    useDisksStore.getState().setDisks(all.filter((disk) => disk.id !== "D:"));
    useDisksStore.getState().setDisks(all);
  });
  await expect(card).toHaveCount(1);
});

test("corrupt stored settings do not stop Explorer requests", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("offloadkit-settings-v1", "{bad"));
  await openDisks(page);
  await expect.poll(() => callsTo(page, "explorer_frontend_ready")).not.toHaveLength(0);
  await emit(page, "explorer://request", { id: "r1", action: "setSource", paths: ["F:\\Footage"] });
  await expect(page.getByTestId("source-endpoint-card")).toContainText("F:\\Footage");
  await expect.poll(() => callsTo(page, "acknowledge_explorer_request")).toEqual([{ requestId: "r1" }]);
});

test("dialogs keep Tab inside and give focus back; menus open submenus with Enter", async ({ page }) => {
  await openDisks(page, { "plugin:app|version": "9.8.7" });
  const menuButton = page.getByRole("button", { name: "Menu ứng dụng" });
  await menuButton.click();
  await page.getByRole("menuitem", { name: "Giới thiệu OffloadKit" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("Phiên bản 9.8.7");
  for (const key of ["Tab", "Tab", "Tab", "Shift+Tab", "Shift+Tab", "Shift+Tab"]) {
    await page.keyboard.press(key);
    expect(await dialog.evaluate((el) => el.contains(document.activeElement))).toBe(true);
  }
  await page.keyboard.press("Escape");
  await expect(menuButton).toBeFocused();

  const card = page.getByTestId("available-disk-card").first();
  const more = card.getByRole("button", { name: "Thêm thao tác cho KHANH VAN" });
  await card.focus();
  await page.keyboard.press("Tab");
  await expect(more).toBeFocused();
  await expect(more).toHaveCSS("opacity", "1");
  await page.keyboard.press("Enter");
  await page.getByRole("menuitem", { name: "Thư mục Nguồn" }).focus();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("menuitem", { name: "Chọn thư mục…" })).toBeFocused();
});

test("the Cascade order can be changed from the Destination menu", async ({ page }) => {
  await openDisks(page);
  await disksStore(page, ["addDestination", "F:"]);
  const cards = page.getByTestId("destination-endpoint-card");
  await cards.nth(0).click({ button: "right" });
  await expect(page.getByRole("menuitem", { name: "Chuyển lên" })).toBeDisabled();
  await page.getByRole("menuitem", { name: "Chuyển xuống" }).click();
  await expect(cards.nth(0)).toContainText("TEMP SSD");
  await expect(cards.nth(1)).toContainText("DATA");
});

test("the path preview cleans values the way the backend does", async ({ page }) => {
  await openDisks(page);
  const preview = await page.evaluate(async (organize) => {
    const { previewDestinationPath } = await import("/src/lib/tokenEngine.ts");
    const now = new Date(2026, 0, 2);
    const elements = [{ name: "Day", value: "HCM/Day 1" }];
    return previewDestinationPath(
      { ...organize, folderTemplate: "{Day}. / ../{Source Name}", renameTemplate: "{Filename}:x", elements } as Parameters<
        typeof previewDestinationPath
      >[0],
      {
        sourceName: "C:\\", counter: 1, counterPadding: 3, fileStem: "C0001", fileExtension: "MP4",
        now, jobStarted: now, elements,
      },
    );
  }, ORGANIZE);
  expect(preview).toBe("HCM_Day 1/C__/C0001_x.MP4");
});
