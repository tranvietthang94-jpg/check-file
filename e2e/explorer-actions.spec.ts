import { expect, test, type Page } from "@playwright/test";

test.describe("path-based endpoint store", () => {
  test.beforeEach(async ({ page }) => {
    await page.goto("/");
  });

  test("keeps disk endpoints working and adds Source and Destination folders", async ({ page }) => {
    const state = await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      const store = useDisksStore.getState();
      store.setEndpoints([], []);
      store.setDisks([
        {
          id: "F:",
          name: "BACKUP",
          mountPoint: "F:\\",
          totalBytes: 100,
          availableBytes: 50,
          isRemovable: true,
          fileSystem: "NTFS",
        },
      ]);

      store.addSource("F:");
      const sourceResult = store.addSourcePath("F:\\Adobe Premiere Pro Auto-Save");
      const destinationResult = store.addDestinationPath("F:\\BACKUP HXM");
      return {
        sources: useDisksStore.getState().sources,
        destinations: useDisksStore.getState().destinations,
        sourceResult,
        destinationResult,
      };
    });

    expect(state.sources[0]).toMatchObject({ id: "F:", diskId: "F:", path: "F:\\" });
    expect(state.sources[1]).toMatchObject({
      diskId: "F:",
      path: "F:\\Adobe Premiere Pro Auto-Save",
    });
    expect(state.destinations[0]).toMatchObject({ diskId: "F:", path: "F:\\BACKUP HXM" });
    expect(state.sourceResult).toMatchObject({ ok: true, added: true });
    expect(state.destinationResult).toMatchObject({ ok: true, added: true });
  });

  test("deduplicates normalized Windows paths case-insensitively", async ({ page }) => {
    const result = await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      const store = useDisksStore.getState();
      store.setEndpoints([], []);
      store.setDisks([]);

      const first = store.addSourcePath("F:\\Footage\\Day 01\\");
      const duplicate = store.addSourcePath("f:/footage/day 01");
      return { first, duplicate, sources: useDisksStore.getState().sources };
    });

    expect(result.first).toMatchObject({ ok: true, added: true });
    expect(result.duplicate).toMatchObject({ ok: true, added: false });
    expect(result.sources).toHaveLength(1);
  });

  test("keeps unknown paths diskless and exposes no eject action", async ({ page }) => {
    const endpoint = await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      const store = useDisksStore.getState();
      store.setEndpoints([], []);
      store.setDisks([]);
      store.addDestinationPath("Z:\\Offline Destination");
      return useDisksStore.getState().destinations[0];
    });

    expect(endpoint).toMatchObject({ diskId: null, path: "Z:\\Offline Destination" });
    const card = page.getByTestId("destination-endpoint-card");
    await expect(card).toHaveCount(1);
    await expect(card.getByTitle("Tháo")).toHaveCount(0);
  });
});

test.describe("Explorer menu registration", () => {
  // Stands in for the registry: the page sees a desktop runtime whose Explorer
  // commands only change this object.
  async function openWithMenu(
    page: Page,
    menu: { installed: boolean; healthy: boolean },
    flags: string[] = [],
  ) {
    await page.goto("/");
    await page.evaluate(
      ({ menu, flags }) => {
        localStorage.clear();
        flags.forEach((flag) => localStorage.setItem(flag, "1"));
        const calls: string[] = [];
        const status = () => ({ ...menu, matchingCommands: 9, message: null });
        Object.assign(window, {
          __TEST_CALLS__: calls,
          __TAURI_INTERNALS__: {
            invoke: async (command: string) => {
              calls.push(command);
              if (command === "install_explorer_integration") menu = { installed: true, healthy: true };
              if (command === "uninstall_explorer_integration") menu = { installed: false, healthy: false };
              return status();
            },
          },
        });
      },
      { menu, flags },
    );
  }

  async function installsOnLaunch(page: Page) {
    return page.evaluate(async () => {
      const calls = (window as Window & { __TEST_CALLS__?: string[] }).__TEST_CALLS__!;
      calls.length = 0;
      const { ensureExplorerMenu } = await import("/src/lib/explorerMenu.ts");
      await ensureExplorerMenu();
      return calls.filter((command) => command === "install_explorer_integration").length;
    });
  }

  const v1 = "offloadkit-explorer-auto-installed-v1";
  const v2 = "offloadkit-explorer-auto-installed-v2";
  const none = { installed: false, healthy: false };
  const stale = { installed: true, healthy: false };

  test("is added on first launch and left alone while healthy", async ({ page }) => {
    await openWithMenu(page, none);
    expect(await installsOnLaunch(page)).toBe(1);
    expect(await installsOnLaunch(page)).toBe(0);
  });

  test("an older menu is upgraded, and one turned off before the upgrade stays off", async ({ page }) => {
    await openWithMenu(page, stale, [v1]);
    expect(await installsOnLaunch(page)).toBe(1);

    await openWithMenu(page, none, [v1]);
    expect(await installsOnLaunch(page)).toBe(0);
    expect(await installsOnLaunch(page)).toBe(0);
  });

  test("comes back after the uninstaller removed it during a manual upgrade", async ({ page }) => {
    await openWithMenu(page, none, [v1, v2]);
    expect(await installsOnLaunch(page)).toBe(1);
  });

  test("Preferences shows a stale menu as on, and turning it off is remembered", async ({ page }) => {
    await openWithMenu(page, stale, [v1, v2]);
    await page.keyboard.press("Control+,");
    const toggle = page.getByRole("checkbox", { name: "Bật menu chuột phải OffloadKit" });
    await expect(toggle).toBeChecked();
    await expect(page.getByText("Tắt rồi bật lại để cài lại")).toBeVisible();

    await toggle.click();
    await expect(toggle).not.toBeChecked();
    expect(await installsOnLaunch(page)).toBe(0);

    await toggle.click();
    await expect(toggle).toBeChecked();
    await expect(page.getByText("Tắt rồi bật lại để cài lại")).toHaveCount(0);
  });
});

test.describe("Explorer frontend event bridge", () => {
  test.beforeEach(async ({ page }) => {
    await page.goto("/?referenceFixture=disks");
    await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      useDisksStore.getState().setEndpoints([], []);
      const testWindow = window as Window & { __OFFLOADKIT_TEST_ACKS__?: string[] };
      testWindow.__OFFLOADKIT_TEST_ACKS__ = [];
      window.addEventListener("offloadkit-test:explorer-ack", ((event: CustomEvent<string>) => {
        testWindow.__OFFLOADKIT_TEST_ACKS__?.push(event.detail);
      }) as EventListener);
    });
  });

  test("set-source event adds Source once, acknowledges, and starts no transfer", async ({ page }) => {
    await page.evaluate(() => {
      const request = {
        id: "source-request-1",
        action: "setSource",
        paths: ["F:\\Adobe Premiere Pro Auto-Save"],
      };
      window.dispatchEvent(
        new CustomEvent("offloadkit-test:explorer-request", { detail: request }),
      );
      window.dispatchEvent(
        new CustomEvent("offloadkit-test:explorer-request", { detail: request }),
      );
    });

    await expect(page.getByTestId("source-endpoint-card")).toHaveCount(1);
    await expect(page.getByTestId("source-endpoint-card")).toContainText(
      "F:\\Adobe Premiere Pro Auto-Save",
    );
    await expect.poll(() => page.evaluate(() =>
      (window as Window & { __OFFLOADKIT_TEST_ACKS__?: string[] }).__OFFLOADKIT_TEST_ACKS__,
    )).toEqual(["source-request-1"]);
    const jobCount = await page.evaluate(async () => {
      const { useTransfersStore } = await import("/src/state/transfersStore.ts");
      return Object.keys(useTransfersStore.getState().jobs).length;
    });
    expect(jobCount).toBe(0);
  });

  test("set-destination event adds Destination", async ({ page }) => {
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent("offloadkit-test:explorer-request", {
          detail: {
            id: "destination-request-1",
            action: "setDestination",
            paths: ["F:\\BACKUP HXM"],
          },
        }),
      );
    });

    await expect(page.getByTestId("destination-endpoint-card")).toHaveCount(1);
    await expect(page.getByTestId("destination-endpoint-card")).toContainText("F:\\BACKUP HXM");
  });

  test("invalid activation displays a clear error", async ({ page }) => {
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent("offloadkit-test:explorer-error", {
          detail: { id: "invalid-request-1", message: "Explorer path does not exist" },
        }),
      );
    });

    await expect(page.getByRole("alert")).toContainText("Explorer path does not exist");
  });

  test("request received before hydration waits until the store is ready", async ({ page }) => {
    const beforeReady = await page.evaluate(async () => {
      const { useExplorerActionStore } = await import("/src/state/explorerActionStore.ts");
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      useExplorerActionStore.setState({ ready: false });
      window.dispatchEvent(
        new CustomEvent("offloadkit-test:explorer-request", {
          detail: {
            id: "startup-request-1",
            action: "setSource",
            paths: ["F:\\Startup Source"],
          },
        }),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
      return useDisksStore.getState().sources.length;
    });
    expect(beforeReady).toBe(0);

    await page.evaluate(async () => {
      const { useExplorerActionStore } = await import("/src/state/explorerActionStore.ts");
      await useExplorerActionStore.getState().markReady();
    });

    await expect(page.getByTestId("source-endpoint-card")).toContainText("F:\\Startup Source");
  });

  test("Copy action acknowledges without mutating composer or transfer state", async ({ page }) => {
    const before = await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      const store = useDisksStore.getState();
      store.addSourcePath("F:\\Existing Source");
      store.addDestinationPath("F:\\Existing Destination");
      return {
        sources: useDisksStore.getState().sources,
        destinations: useDisksStore.getState().destinations,
      };
    });

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent("offloadkit-test:explorer-request", {
          detail: {
            id: "copy-request-1",
            action: "copy",
            paths: ["F:\\Footage\\A001.mov", "F:\\Footage\\CARD_B"],
          },
        }),
      );
    });

    await expect.poll(() => page.evaluate(() =>
      (window as Window & { __OFFLOADKIT_TEST_ACKS__?: string[] }).__OFFLOADKIT_TEST_ACKS__,
    )).toEqual(["copy-request-1"]);
    const after = await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      const { useTransfersStore } = await import("/src/state/transfersStore.ts");
      return {
        sources: useDisksStore.getState().sources,
        destinations: useDisksStore.getState().destinations,
        jobCount: Object.keys(useTransfersStore.getState().jobs).length,
      };
    });
    expect(after.sources).toEqual(before.sources);
    expect(after.destinations).toEqual(before.destinations);
    expect(after.jobCount).toBe(0);
    await expect(page.getByRole("alert")).toHaveCount(0);
  });

  test("Paste resets composer and starts one safe selected-path copy with current settings", async ({ page }) => {
    await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      const { useSettingsStore } = await import("/src/state/settingsStore.ts");
      const { useOrganizeStore } = await import("/src/state/organizeStore.ts");
      useDisksStore.getState().addSourcePath("F:\\Old Source");
      useDisksStore.getState().addDestinationPath("F:\\Old Destination");
      useSettingsStore.setState({
        verificationMode: "source",
        checksumAlgorithm: "md5",
        moveSameVolume: true,
        legacyChecksumEnabled: true,
        legacyChecksumAlgorithm: "sha1",
        saveLogToDestination: false,
        createPerFileMhl: true,
      });
      useOrganizeStore.setState({ flatten: true, skipModificationDateCheck: true });
      const testWindow = window as Window & {
        __OFFLOADKIT_TEST_START_TRANSFER__?: (payload: unknown) => string;
        __OFFLOADKIT_TEST_STARTS__?: unknown[];
      };
      testWindow.__OFFLOADKIT_TEST_STARTS__ = [];
      testWindow.__OFFLOADKIT_TEST_START_TRANSFER__ = (payload) => {
        testWindow.__OFFLOADKIT_TEST_STARTS__?.push(payload);
        return "paste-group-1";
      };
    });

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent("offloadkit-test:explorer-request", {
          detail: {
            id: "paste-request-1",
            action: "paste",
            paths: ["F:\\BACKUP HXM"],
            sourceSelection: {
              commonRoot: "F:\\Footage",
              selectedPaths: ["F:\\Footage\\CARD_A", "F:\\Footage\\A001.wav"],
            },
            destinationPath: "F:\\BACKUP HXM",
          },
        }),
      );
    });

    await expect.poll(() => page.evaluate(() =>
      (window as Window & { __OFFLOADKIT_TEST_ACKS__?: string[] }).__OFFLOADKIT_TEST_ACKS__,
    )).toEqual(["paste-request-1"]);
    const state = await page.evaluate(async () => {
      const { useDisksStore } = await import("/src/state/disksStore.ts");
      const { useGroupsStore } = await import("/src/state/groupsStore.ts");
      return {
        sources: useDisksStore.getState().sources,
        destinations: useDisksStore.getState().destinations,
        group: useGroupsStore.getState().groups["paste-group-1"],
        starts: (window as Window & { __OFFLOADKIT_TEST_STARTS__?: unknown[] })
          .__OFFLOADKIT_TEST_STARTS__,
      };
    });

    expect(state.sources).toHaveLength(1);
    expect(state.sources[0]).toMatchObject({
      path: "F:\\Footage",
      selectedPaths: ["F:\\Footage\\CARD_A", "F:\\Footage\\A001.wav"],
    });
    expect(state.destinations).toHaveLength(1);
    expect(state.destinations[0]).toMatchObject({ path: "F:\\BACKUP HXM" });
    expect(state.group).toMatchObject({
      id: "paste-group-1",
      mode: "parallel",
      expectedJobCount: 1,
    });
    expect(state.starts).toEqual([
      expect.objectContaining({
        source: "F:\\Footage",
        selectedPaths: ["F:\\Footage\\CARD_A", "F:\\Footage\\A001.wav"],
        destinations: ["F:\\BACKUP HXM"],
        mode: "parallel",
        verificationMode: "source",
        checksumAlgorithm: "md5",
        moveAfterTransfer: false,
        moveSameVolume: false,
        legacyChecksumAlgorithm: "sha1",
        saveLogToDestination: false,
        createPerFileMhl: true,
        organize: expect.objectContaining({ flatten: true, skipModificationDateCheck: true }),
      }),
    ]);
  });
});
