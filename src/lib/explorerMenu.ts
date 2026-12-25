import { explorerIntegrationStatus, installExplorerIntegration } from "./tauri";

const INSTALLED_V1 = "offloadkit-explorer-auto-installed-v1";
const INSTALLED_V2 = "offloadkit-explorer-auto-installed-v2";
const TURNED_OFF = "offloadkit-explorer-menu-turned-off";

/** Called when the user switches the Explorer menu on or off in Preferences. */
export function rememberExplorerMenuChoice(enabled: boolean): void {
  if (enabled) localStorage.removeItem(TURNED_OFF);
  else localStorage.setItem(TURNED_OFF, "1");
}

/** Adds the Explorer menu on first launch and repairs it after the app moved
 * or gained new entries, unless the user turned it off. */
export async function ensureExplorerMenu(): Promise<void> {
  if (localStorage.getItem(TURNED_OFF)) return;
  const status = await explorerIntegrationStatus();
  // v1 kept no record of turning the menu off: added once and gone means that.
  if (localStorage.getItem(INSTALLED_V1) && !localStorage.getItem(INSTALLED_V2) && !status.installed) {
    rememberExplorerMenuChoice(false);
    return;
  }
  if (!status.healthy) await installExplorerIntegration();
  localStorage.setItem(INSTALLED_V2, "1");
}
