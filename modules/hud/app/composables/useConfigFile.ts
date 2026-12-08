/**
 * Saves to the shared HUD config file.
 * Every module keeps its state under its own keys in one JSON blob. A save
 * sends only those keys; Rust merges them into the stored file under one lock
 * (`save_config`). A read-modify-write here lost changes: every HUD window
 * runs its own copy of this queue, so two windows that read the same
 * pre-state each saved over the other's change. The queue still keeps one
 * window's saves in order.
 */

let _writeQueue: Promise<void> = Promise.resolve();

async function _write(module: string, mutate: (config: any) => void) {
  const { invoke } = await import("@tauri-apps/api/core");
  const patch: Record<string, unknown> = {};
  mutate(patch);
  await invoke("plugin:hud|save_config", { config: JSON.stringify(patch) });
  emitSync(module);
}

/**
 * Store this module's keys. `mutate` sets them on the object it is given (it
 * starts empty, the stored config is not read here) when the write's turn
 * comes, so it must read the state it persists at that moment. Rejects like a
 * plain save — callers keep their own error handling.
 */
export function updateConfigFile(
  module: string,
  mutate: (config: any) => void,
): Promise<void> {
  const write = _writeQueue.then(() => _write(module, mutate));
  // A failed write must not poison the chain for the writers behind it
  _writeQueue = write.catch(() => {});
  return write;
}
