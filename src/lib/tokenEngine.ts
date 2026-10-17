import type { DateTimeOverride, ElementDefinition, OrganizeSettings } from "../types/organize";

/**
 * Display-only mirror of src-tauri/src/organize.rs's token engine, used for
 * the live rename/folder preview. The actual destination path used during a
 * real transfer is always computed in Rust -- this never touches disk.
 */
export interface TokenPreviewContext {
  sourceName: string;
  counter: number;
  counterPadding: number;
  fileStem: string;
  fileExtension: string;
  /** Shoot date fed into the plain `{YYYY}{MM}{DD}` etc. tokens -- see `effectiveJobDate`. */
  jobStarted: Date;
  /** Stands in for per-file and content-oldest timestamps alike. */
  now: Date;
  elements: ElementDefinition[];
  /** Reel id (`A001`). Omitted previews render the token as empty. */
  reel?: string;
  /** Camera letter (`A`). */
  camera?: string;
}

/**
 * Display-only mirror of `organize::effective_job_date` -- resolves a
 * `DateTimeOverride` against the real clock for the live preview only.
 */
export function effectiveJobDate(now: Date, dateOverride: DateTimeOverride): Date {
  if (dateOverride.mode === "manual") {
    if (dateOverride.manualDate) {
      const [y, m, d] = dateOverride.manualDate.split("-").map(Number);
      if (Number.isFinite(y) && Number.isFinite(m) && Number.isFinite(d)) {
        const pinned = new Date(now);
        pinned.setFullYear(y, m - 1, d);
        return pinned;
      }
    }
    return now;
  }

  if (dateOverride.rolloverAt4am && now.getHours() < 4) {
    const rolled = new Date(now);
    rolled.setDate(rolled.getDate() - 1);
    return rolled;
  }
  return now;
}

function pad(n: number, width: number): string {
  return String(Math.max(0, Math.trunc(n))).padStart(width, "0");
}

function isoDate(d: Date): string {
  const y = String(d.getFullYear()).padStart(4, "0");
  const m = String(d.getMonth() + 1).padStart(2, "0");
  const day = String(d.getDate()).padStart(2, "0");
  return `${y}-${m}-${day}`;
}

function dateTokens(prefix: string, d: Date): [string, string][] {
  return [
    [`{${prefix}YYYY}`, String(d.getFullYear()).padStart(4, "0")],
    [`{${prefix}YY}`, String(d.getFullYear() % 100).padStart(2, "0")],
    [`{${prefix}MM}`, String(d.getMonth() + 1).padStart(2, "0")],
    [`{${prefix}DD}`, String(d.getDate()).padStart(2, "0")],
    [`{${prefix}hh}`, String(d.getHours()).padStart(2, "0")],
    [`{${prefix}mm}`, String(d.getMinutes()).padStart(2, "0")],
    [`{${prefix}ss}`, String(d.getSeconds()).padStart(2, "0")],
  ];
}

export function renderTemplate(template: string, ctx: TokenPreviewContext): string {
  const tokens: [string, string][] = [
    ["{Source Name}", ctx.sourceName],
    ["{Counter}", pad(ctx.counter, ctx.counterPadding)],
    ["{Filename}", ctx.fileStem],
    ["{File Counter}", pad(ctx.counter, 5)],
    ["{File Extension}", ctx.fileExtension],
    ["{Reel}", ctx.reel ?? ""],
    ["{Camera}", ctx.camera ?? ""],
    ["{reel}", ctx.reel ?? ""],
    ["{camera}", ctx.camera ?? ""],
    ["{source}", ctx.sourceName],
    ["{counter}", pad(ctx.counter, ctx.counterPadding)],
    // `{date:YYYY-MM-DD}` contains the `{date}` prefix, so it is replaced first.
    ["{date:YYYY-MM-DD}", isoDate(ctx.jobStarted)],
    ["{date}", isoDate(ctx.jobStarted)],
    ["{year}", String(ctx.jobStarted.getFullYear()).padStart(4, "0")],
    ["{month}", String(ctx.jobStarted.getMonth() + 1).padStart(2, "0")],
    ...dateTokens("", ctx.jobStarted),
    ...dateTokens("File ", ctx.now),
    ...dateTokens("Content ", ctx.now),
    ...ctx.elements
      .filter((e) => e.name.trim() !== "")
      .map((e): [string, string] => [`{${e.name.trim()}}`, e.value]),
  ];

  let rendered = template;
  for (const [token, value] of tokens) {
    rendered = rendered.split(token).join(value);
  }
  return rendered;
}

function buildFileName(
  template: string | null,
  ctx: TokenPreviewContext,
): string {
  const original = ctx.fileExtension ? `${ctx.fileStem}.${ctx.fileExtension}` : ctx.fileStem;
  if (!template) return original;
  const rendered = renderTemplate(template, ctx);
  if (!ctx.fileExtension || template.includes("{File Extension}")) return rendered;
  return `${rendered}.${ctx.fileExtension}`;
}

/** Renders a sample destination path for the Organize panel's live preview. */
export function previewDestinationPath(settings: OrganizeSettings, ctx: TokenPreviewContext): string {
  const fileName = buildFileName(settings.renameTemplate, ctx);

  let folder = "";
  if (settings.flatten) {
    folder = "";
  } else if (settings.folderTemplate) {
    folder = renderTemplate(settings.folderTemplate, ctx);
  } else {
    folder = "CLIP"; // illustrative stand-in for "original subfolder structure"
  }

  const rendered = folder ? `${folder}/${fileName}` : fileName;
  return settings.forceUnderscores ? rendered.split(" ").join("_") : rendered;
}
