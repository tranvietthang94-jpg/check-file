import { expect, test } from "@playwright/test";

test.beforeEach(async ({ page }) => {
  await page.goto("/?referenceFixture=disks");
});

test("disk context menu stays inside the viewport near the bottom-right edge", async ({ page }) => {
  await page.getByTestId("available-disk-card").last().click({ button: "right" });

  const menu = page.getByRole("menu").first();
  await expect(menu).toBeVisible();
  const box = await menu.boundingBox();
  expect(box).not.toBeNull();
  expect(box!.x).toBeGreaterThanOrEqual(0);
  expect(box!.y).toBeGreaterThanOrEqual(0);
  expect(box!.x + box!.width).toBeLessThanOrEqual(1440);
  expect(box!.y + box!.height).toBeLessThanOrEqual(900);
});

test("disk context menu supports keyboard selection and restores focus", async ({ page }) => {
  const card = page.getByTestId("available-disk-card").first();
  await card.focus();
  await card.click({ button: "right" });

  const menu = page.getByRole("menu").first();
  await expect(menu).toBeVisible();
  await page.keyboard.press("ArrowDown");
  await expect(page.getByRole("menuitem").first()).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(menu).toBeHidden();
  await expect(card).toBeFocused();
});

test("submenu remains reachable and stays inside the viewport", async ({ page }) => {
  const card = page.getByTestId("available-disk-card").last();
  await card.click({ button: "right" });

  const sourceFolderItem = page.getByRole("menuitem", { name: "Thư mục Nguồn" });
  await sourceFolderItem.hover();
  const submenu = page.getByRole("menu").nth(1);
  await expect(submenu).toBeVisible();
  await page.getByRole("menuitem", { name: "Chọn thư mục…" }).first().hover();
  await expect(submenu).toBeVisible();

  const box = await submenu.boundingBox();
  expect(box).not.toBeNull();
  expect(box!.x).toBeGreaterThanOrEqual(8);
  expect(box!.x + box!.width).toBeLessThanOrEqual(1432);
  expect(box!.y).toBeGreaterThanOrEqual(8);
  expect(box!.y + box!.height).toBeLessThanOrEqual(892);
});

test("unused role is disabled on a free disk and returns an assigned disk to the grid", async ({ page }) => {
  const freeCard = page.getByTestId("available-disk-card").first();
  await freeCard.click({ button: "right" });
  await expect(page.getByRole("menuitem", { name: "Đặt làm không dùng" })).toBeDisabled();
  await page.keyboard.press("Escape");

  const destination = page.getByTestId("destination-endpoint-card");
  await expect(destination).toHaveCount(1);
  await destination.click({ button: "right" });
  await page.getByRole("menuitem", { name: "Đặt làm không dùng" }).click();

  await expect(destination).toHaveCount(0);
  await expect(page.getByTestId("available-disk-card").filter({ hasText: "DATA" })).toHaveCount(1);
});

test("keyboard opens and closes a submenu", async ({ page }) => {
  await page.getByTestId("available-disk-card").first().click({ button: "right" });
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowDown");
  await expect(page.getByRole("menuitem", { name: "Thư mục Nguồn" })).toBeFocused();
  await page.keyboard.press("ArrowRight");
  await expect(page.getByRole("menu").nth(1)).toBeVisible();
  await expect(page.getByRole("menuitem", { name: "Chọn thư mục…" }).first()).toBeFocused();
  await page.keyboard.press("ArrowLeft");
  await expect(page.getByRole("menu")).toHaveCount(1);
  await expect(page.getByRole("menuitem", { name: "Thư mục Nguồn" })).toBeFocused();
});
