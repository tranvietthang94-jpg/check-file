import { expect, test } from "@playwright/test";
import { callsTo, installTauriMock } from "./tauri-mock";

async function enableAutoEject(page: import("@playwright/test").Page) {
  await page.addInitScript(() => {
    localStorage.setItem(
      "offloadkit-settings-v1",
      JSON.stringify({ state: { autoEjectEnabled: true }, version: 0 }),
    );
  });
}

test("auto Eject runs once after every expected group job completes cleanly", async ({ page }) => {
  const mounts: string[] = [];
  await enableAutoEject(page);
  await installTauriMock(page, { get_volume_signature: "fixture-volume" });
  await page.exposeFunction("recordAutoEject", (mount: string) => mounts.push(mount));
  await page.addInitScript(() => {
    (window as Window & { __OFFLOADKIT_TEST_EJECT__?: (mount: string) => void }).__OFFLOADKIT_TEST_EJECT__ =
      (mount) => void (window as Window & { recordAutoEject?: (value: string) => void }).recordAutoEject?.(mount);
  });

  await page.goto("/?referenceFixture=autoEject");
  await expect.poll(() => mounts).toEqual(["D:\\"]);
});

for (const [name, signature] of [
  ["another card is at that letter", "another-card"],
  ["the card cannot be identified", null],
] as const) {
  test(`auto Eject leaves the drive alone when ${name}`, async ({ page }) => {
    await enableAutoEject(page);
    await installTauriMock(page, { get_volume_signature: signature });
    await page.goto("/?referenceFixture=autoEject");
    await expect.poll(() => callsTo(page, "get_volume_signature")).toHaveLength(1);
    await page.waitForTimeout(200);
    expect(await callsTo(page, "eject_disk")).toEqual([]);
  });
}

test("auto Eject never acts later on a group that finished while it was off or the card was gone", async ({ page }) => {
  await installTauriMock(page, { get_volume_signature: "fixture-volume" });
  await page.goto("/?referenceFixture=autoEject");
  await page.getByTestId("transfer-job-row").waitFor();
  await page.evaluate(async () => {
    const { useSettingsStore } = await import("/src/state/settingsStore.ts");
    useSettingsStore.getState().setAutoEjectEnabled(true);
  });

  // A second group finishes cleanly while its card is unplugged; the card
  // comes back afterwards.
  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    const { useGroupsStore } = await import("/src/state/groupsStore.ts");
    const { useTransfersStore } = await import("/src/state/transfersStore.ts");
    const pause = () => new Promise((resolve) => setTimeout(resolve, 50));
    const all = useDisksStore.getState().disks;
    useDisksStore.getState().setDisks(all.filter((disk) => disk.id !== "D:"));
    await pause();
    const job = Object.values(useTransfersStore.getState().jobs)[0];
    useTransfersStore.getState().addJob({ ...job, id: "late", groupId: "late-group" });
    useGroupsStore.getState().addJobToGroup("late-group", "late");
    useGroupsStore.getState().setGroupMeta("late-group", "parallel", "CARD", ["DATA"]);
    await pause();
    useDisksStore.getState().setDisks(all);
  });
  await page.waitForTimeout(200);
  expect(await callsTo(page, "eject_disk")).toEqual([]);
});

test("auto Eject waits when a cascade job has not been created yet", async ({ page }) => {
  const mounts: string[] = [];
  await enableAutoEject(page);
  await page.exposeFunction("recordAutoEject", (mount: string) => mounts.push(mount));
  await page.addInitScript(() => {
    (window as Window & { __OFFLOADKIT_TEST_EJECT__?: (mount: string) => void }).__OFFLOADKIT_TEST_EJECT__ =
      (mount) => void (window as Window & { recordAutoEject?: (value: string) => void }).recordAutoEject?.(mount);
  });

  await page.goto("/?referenceFixture=autoEjectPending");
  await page.getByRole("button", { name: "Truyền tải" }).waitFor();
  await page.waitForTimeout(300);
  expect(mounts).toEqual([]);
});
