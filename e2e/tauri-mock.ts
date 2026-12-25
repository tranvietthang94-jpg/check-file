import type { Page } from "@playwright/test";

type MockWindow = Window & {
  __MOCK_CALLS__: { cmd: string; args: Record<string, unknown> }[];
  __MOCK_REPLIES__: Record<string, unknown>;
  __MOCK_EMIT__: (event: string, payload: unknown) => void;
};

/**
 * Stands in for the Tauri runtime so a spec can send backend events and see
 * which commands the UI calls. A reply of `{ __error: "..." }` rejects, a
 * command without a reply resolves with `null`.
 */
export async function installTauriMock(page: Page, replies: Record<string, unknown> = {}) {
  await page.addInitScript((initialReplies) => {
    const mock = window as unknown as MockWindow;
    const callbacks = new Map<number, (event: unknown) => void>();
    const listeners = new Map<number, { event: string; handler: number }>();
    let nextId = 1;
    mock.__MOCK_CALLS__ = [];
    mock.__MOCK_REPLIES__ = initialReplies;
    mock.__MOCK_EMIT__ = (event, payload) => {
      for (const listener of listeners.values()) {
        if (listener.event === event) callbacks.get(listener.handler)?.({ event, payload });
      }
    };
    Object.assign(window, {
      __TAURI_EVENT_PLUGIN_INTERNALS__: {
        unregisterListener: (_event: string, id: number) => listeners.delete(id),
      },
      __TAURI_INTERNALS__: {
        transformCallback: (callback: (event: unknown) => void) => {
          callbacks.set(nextId, callback);
          return nextId++;
        },
        invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
          if (cmd === "plugin:event|listen") {
            listeners.set(nextId, { event: args.event as string, handler: args.handler as number });
            return nextId++;
          }
          mock.__MOCK_CALLS__.push({ cmd, args });
          const reply = mock.__MOCK_REPLIES__[cmd] as { __error?: string } | null | undefined;
          if (reply?.__error) throw reply.__error;
          return reply ?? null;
        },
      },
    });
  }, replies);
}

export function setReply(page: Page, cmd: string, reply: unknown) {
  return page.evaluate(
    ([name, value]) => {
      (window as unknown as MockWindow).__MOCK_REPLIES__[name as string] = value;
    },
    [cmd, reply],
  );
}

export function emit(page: Page, event: string, payload: unknown) {
  return page.evaluate(
    ([name, value]) => (window as unknown as MockWindow).__MOCK_EMIT__(name as string, value),
    [event, payload],
  );
}

/** Arguments of every call to `cmd` so far. */
export function callsTo(page: Page, cmd: string): Promise<Record<string, unknown>[]> {
  return page.evaluate(
    (name) =>
      (window as unknown as MockWindow).__MOCK_CALLS__
        .filter((call) => call.cmd === name)
        .map((call) => call.args),
    cmd,
  );
}
