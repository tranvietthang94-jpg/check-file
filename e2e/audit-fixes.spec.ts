import { expect, test } from "@playwright/test";

test("Move tick is dropped when Move stops being possible and does not come back", async ({ page }) => {
  await page.goto("/?referenceFixture=disks");
  await page.getByTestId("disks-shell").waitFor();
  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    useDisksStore.getState().addSource("D:");
  });

  const move = page.getByTestId("add-transfers-bar").getByRole("checkbox", { name: "Di chuyển" });
  await move.check();
  await expect(move).toBeChecked();

  // A second Destination makes Move impossible...
  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    useDisksStore.getState().addDestination("G:");
  });
  await expect(move).toBeDisabled();
  await expect(move).not.toBeChecked();

  // ...and removing it again must not re-arm the delete.
  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    useDisksStore.getState().removeDestination("G:");
  });
  await expect(move).toBeEnabled();
  await expect(move).not.toBeChecked();
});

test("auto Source does not put back a source the user removed", async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem(
      "offloadkit-settings-v1",
      JSON.stringify({
        state: { autoSourceEnabled: true, autoSourcePattern: "KHANH*", autoEjectEnabled: false },
        version: 0,
      }),
    );
  });
  await page.goto("/?referenceFixture=disks");
  const sources = page.getByTestId("source-endpoint-card");
  await expect(sources).toHaveCount(1);

  // Removed by the user, then the disk list refreshes with the same disks.
  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    const store = useDisksStore.getState();
    store.removeSource("D:");
    store.setDisks([...store.disks]);
  });
  await expect(page.getByTestId("available-disk-card").filter({ hasText: "KHANH VAN" })).toHaveCount(1);
  await expect(sources).toHaveCount(0);

  // Unplugging and plugging the card back in is a new appearance: added again.
  await page.evaluate(async () => {
    const { useDisksStore } = await import("/src/state/disksStore.ts");
    const all = useDisksStore.getState().disks;
    useDisksStore.getState().setDisks(all.filter((disk) => disk.id !== "D:"));
    await new Promise((resolve) => setTimeout(resolve, 50));
    useDisksStore.getState().setDisks(all);
  });
  await expect(sources).toHaveCount(1);
});

test("loading a preset refreshes the Organize fields that keep their own text", async ({ page }) => {
  await page.goto("/?referenceFixture=disks");
  await page.getByTestId("disks-shell").waitFor();
  await page.keyboard.press("Control+3");

  const patterns = page.getByPlaceholder(".xml, proxy, .tmp");
  await patterns.fill(".tmp");

  // Outside Tauri the preset list cannot be fetched, so it is seeded here.
  await page.evaluate(async () => {
    const { usePresetsStore } = await import("/src/state/presetsStore.ts");
    const { useOrganizeStore } = await import("/src/state/organizeStore.ts");
    const organize = JSON.parse(JSON.stringify(useOrganizeStore.getState()));
    usePresetsStore.setState({
      loading: false,
      presets: [
        {
          name: "A-Cam",
          verificationMode: "sourceAndDestination",
          checksumAlgorithm: "xxh64",
          organize: {
            ...organize,
            selectiveCopy: { mode: "exclude", patterns: [".xml", "proxy"] },
            bundleIgnore: { name: "PRIVATE", maxSizeBytes: 20 * 1024 * 1024 },
          },
        },
      ],
    });
  });
  await page.getByRole("button", { name: "Tải", exact: true }).click();

  await expect(patterns).toHaveValue(".xml, proxy");
  await expect(page.getByPlaceholder("Tên thư mục (vd: PRIVATE)")).toHaveValue("PRIVATE");
});
