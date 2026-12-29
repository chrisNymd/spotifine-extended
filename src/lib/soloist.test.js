import { expect, test } from "bun:test";
import { installStateStub, installTauriMock, settle } from "./test-tauri-mock.js";

installStateStub();
const { soloist, watchSoloist, installOrUpdateSoloist } = await import("./soloist.svelte.js");
const { api, appSettings } = await import("./state.svelte.js");

test("exclusive mode checks do not change playback preferences and a rejected request can be turned off", async () => {
  const previous = appSettings.soloist_exclusive_mode;
  const writes = [];
  const mock = installTauriMock((command, args) => {
    if (command === "soloist_exclusive_supported") return Promise.resolve(false);
    if (command === "set_soloist_exclusive_mode") {
      writes.push(args.enabled);
      if (args.enabled) return Promise.reject(new Error("Unavailable"));
      return Promise.resolve({ soloist_exclusive_mode: false });
    }
  });
  try {
    appSettings.soloist_exclusive_mode = false;
    expect(await api.soloistExclusiveSupported()).toBe(false);
    expect(writes).toEqual([]);
    await expect(api.setSoloistExclusiveMode(true)).rejects.toThrow("Unavailable");
    expect(appSettings.soloist_exclusive_mode).toBe(false);

    // A previous installation may already have saved an exclusive request.
    appSettings.soloist_exclusive_mode = true;
    expect(await api.soloistExclusiveSupported()).toBe(false);
    expect(appSettings.soloist_exclusive_mode).toBe(true);
    await api.setSoloistExclusiveMode(false);
    expect(appSettings.soloist_exclusive_mode).toBe(false);
    expect(writes).toEqual([true, false]);
  } finally {
    appSettings.soloist_exclusive_mode = previous;
    mock.restore();
  }
});

test("choosing an exclusive output preserves the mode and rejects disconnected devices", async () => {
  const previous = { output: appSettings.soloist_exclusive_output, mode: appSettings.soloist_exclusive_mode };
  const devices = [{ id: "speakers", name: "Speakers", supports_44100: true, is_default: false }];
  const mock = installTauriMock((command, args) => {
    if (command === "soloist_exclusive_outputs") return Promise.resolve(devices);
    if (command === "set_soloist_exclusive_output") {
      if (args.id === "unplugged") return Promise.reject(new Error("Disconnected"));
      return Promise.resolve({ soloist_exclusive_output: args.id, soloist_exclusive_mode: true });
    }
  });
  try {
    appSettings.soloist_exclusive_mode = false;
    expect(await api.soloistExclusiveOutputs()).toEqual(devices);
    await api.setSoloistExclusiveOutput("speakers");
    expect(appSettings.soloist_exclusive_mode).toBe(false);
    await expect(api.setSoloistExclusiveOutput("unplugged")).rejects.toThrow("Disconnected");
    expect(appSettings.soloist_exclusive_output).toBe("speakers");
    await api.setSoloistExclusiveOutput("");
    expect(appSettings.soloist_exclusive_output).toBe("");
  } finally {
    appSettings.soloist_exclusive_output = previous.output;
    appSettings.soloist_exclusive_mode = previous.mode;
    mock.restore();
  }
});

test("Soloist stays ready across a late update reply and a failed check", async () => {
  const reply = Promise.withResolvers();
  const initial = { state: "ready", installed: true, version: "2.0.0.40" };
  const ready = { ...initial, version: "2.1.1.16" };
  let checks = 0;
  const mock = installTauriMock((command) => {
    if (command === "soloist_status") return Promise.resolve(initial);
    if (command === "plugin:event|unlisten") return Promise.resolve();
    if (command === "soloist_install_or_update") {
      return ++checks === 1 ? reply.promise : Promise.reject(new Error("Update failed"));
    }
  });
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: (event) => mock.handlers.delete(event) };
  const stop = watchSoloist();
  try {
    await settle();
    const update = installOrUpdateSoloist();
    mock.emit("soloist-status", ready);
    reply.resolve({ status: { ...ready, state: "starting" }, updated: true });
    expect((await update).updated).toBe(true);
    expect(soloist.status).toEqual(ready);
    await expect(installOrUpdateSoloist()).rejects.toThrow("Update failed");
    expect(soloist.status).toEqual(ready);
    expect(soloist.error).toBe("");
  } finally {
    stop();
    mock.restore();
  }
});

test("Soloist pulls current status after registering and on remount", async () => {
  let status = { supported: true, state: "starting" };
  const mock = installTauriMock((command) => {
    if (command === "soloist_status") return Promise.resolve(status);
    if (command === "plugin:event|unlisten") return Promise.resolve();
  });
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const registration = Promise.withResolvers();
  window.__TAURI_INTERNALS__.invoke = (command, args) => command === "plugin:event|listen"
    ? registration.promise.then(() => invoke(command, args))
    : invoke(command, args);
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: (event) => mock.handlers.delete(event) };

  let stop = watchSoloist();
  try {
    await settle();
    status = { supported: true, state: "ready" };
    mock.emit("soloist-status", status);
    registration.resolve();
    await settle();
    expect(soloist.status?.state).toBe("ready");

    stop();
    status = { supported: true, state: "off" };
    mock.emit("soloist-status", status);
    stop = watchSoloist();
    await settle();
    expect(soloist.status?.state).toBe("off");
  } finally {
    stop();
    mock.restore();
  }
});
