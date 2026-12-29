import { afterEach, beforeEach, expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";

installStateStub();

const originalStorage = globalThis.localStorage;
let store = new Map();

function installStorageMock() {
  store = new Map();
  globalThis.localStorage = {
    getItem: (key) => (store.has(key) ? store.get(key) : null),
    setItem: (key, value) => store.set(key, String(value)),
    removeItem: (key) => store.delete(key),
  };
}

let mock;
const state = await import("./state.svelte.js?last-route");

beforeEach(() => {
  installStorageMock();
  mock = installTauriMock((command) => {
    if (command === "get_presentation") return Promise.resolve(null);
    if (command === "get_state") {
      return Promise.resolve({
        playback: { ready: false, auth_state: "ready", username: "alice", playing: false },
        playlists: [],
        playlist_tree: [],
        library_fresh: false,
        settings: {},
      });
    }
    if (command === "search") {
      return Promise.resolve({ tracks: [], albums: [], playlists: [], artists: [], shows: [], episodes: [] });
    }
    return Promise.resolve(null);
  });
  state.applySession({ auth_state: "logged_out", username: null });
});

afterEach(() => {
  mock?.restore();
  globalThis.localStorage = originalStorage;
});

test("last visited route and search query restore per account and ignore transient routes", () => {
  state.applySession({ auth_state: "ready", username: "alice" });
  expect(state.route).toEqual({ name: "library", id: null, param: null });

  state.navigate("playlist", "pl-123");
  expect(state.route).toEqual({ name: "playlist", id: "pl-123", param: null });

  // Transient track-editor must not overwrite the last restorable route.
  state.navigate("track-editor", "tr-1", "pl-123");
  expect(state.route.name).toBe("track-editor");

  // Switching away to another account starts clean or restores that account's own route.
  state.applySession({ auth_state: "ready", username: "bob" });
  expect(state.route).toEqual({ name: "library", id: null, param: null });
  state.navigate("search");
  state.submitSearch("daft punk");

  // Returning to alice restores alice's playlist route, not track-editor or bob's search.
  state.applySession({ auth_state: "ready", username: "alice" });
  expect(state.route).toEqual({ name: "playlist", id: "pl-123", param: null });

  // Returning to bob restores bob's search route and query.
  state.applySession({ auth_state: "ready", username: "bob" });
  expect(state.route).toEqual({ name: "search", id: null, param: null });
  expect(state.search.query).toBe("daft punk");
});

test("settings sections support history, direct engine links and per-account restore", () => {
  state.applySession({ auth_state: "ready", username: "alice" });
  state.navigate("settings");
  state.navigate("settings", "playback-engine");
  state.navigate("settings", "diagnostics");
  state.goBack();
  expect(state.route).toEqual({ name: "settings", id: "playback-engine", param: null });
  state.goForward();
  expect(state.route.id).toBe("diagnostics");
  state.applySession({ auth_state: "ready", username: "bob" });
  expect(state.route.name).toBe("library");
  state.applySession({ auth_state: "ready", username: "alice" });
  expect(state.route).toEqual({ name: "settings", id: "diagnostics", param: null });
});

test("explicit navigation before session settles is not overwritten by stored route", () => {
  store.set("sr.last-route:alice", JSON.stringify({ name: "playlist", id: "old-pl", param: null, query: "" }));
  state.navigate("queue");
  state.applySession({ auth_state: "ready", username: "alice" });
  expect(state.route).toEqual({ name: "queue", id: null, param: null });
});

test("local files route is hidden by default, skipped in history when disabled, and waits for settings on restore", async () => {
  expect(state.appSettings.local_files_enabled).toBe(false);

  store.set("sr.last-route:carol", JSON.stringify({ name: "local", id: null, param: null, query: "" }));
  mock.restore();
  mock = installTauriMock((command, args) => {
    if (command === "get_presentation") return Promise.resolve(null);
    if (command === "get_state") {
      return Promise.resolve({
        playback: { ready: true, auth_state: "ready", username: "carol", playing: false },
        playlists: [],
        playlist_tree: [],
        library_fresh: false,
        settings: { local_files_enabled: true, setup_completed: true },
      });
    }
    if (command === "set_local_files_enabled") {
      return Promise.resolve({ local_files_enabled: !!args.enabled, setup_completed: true });
    }
    return Promise.resolve(null);
  });

  // Saved local route must wait for settings before deciding, then restore when enabled.
  const fresh = await import("./state.svelte.js?local-restore");
  fresh.applySession({ auth_state: "ready", username: "carol" });
  expect(fresh.settingsState.loaded).toBe(false);
  expect(fresh.route.name).toBe("library");
  await fresh.initEvents();
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(fresh.settingsState.loaded).toBe(true);
  expect(fresh.appSettings.local_files_enabled).toBe(true);
  expect(fresh.route).toEqual({ name: "local", id: null, param: null });

  // History hides local when turned back off, and direct navigation is blocked.
  fresh.navigate("settings", "library");
  expect(fresh.canGoBack()).toBe(true);
  await fresh.api.setLocalFilesEnabled(false);
  expect(fresh.appSettings.local_files_enabled).toBe(false);
  expect(fresh.canGoBack()).toBe(false);
  fresh.navigate("local");
  expect(fresh.route).toEqual({ name: "settings", id: "library", param: null });

  // Turning it back on restores direct navigation and middle-of-history skipping.
  await fresh.api.setLocalFilesEnabled(true);
  expect(fresh.canGoBack()).toBe(true);
  fresh.navigate("library");
  fresh.navigate("local");
  fresh.navigate("settings", "library");
  await fresh.api.setLocalFilesEnabled(false);
  fresh.goBack();
  expect(fresh.route).toEqual({ name: "library", id: null, param: null });
  fresh.goForward();
  expect(fresh.route).toEqual({ name: "settings", id: "library", param: null });
});

test("saved local route is ignored when settings load with local files disabled", async () => {
  store.set("sr.last-route:dave", JSON.stringify({ name: "local", id: null, param: null, query: "" }));
  mock.restore();
  mock = installTauriMock((command) => {
    if (command === "get_presentation") return Promise.resolve(null);
    if (command === "get_state") {
      return Promise.resolve({
        playback: { ready: true, auth_state: "ready", username: "dave", playing: false },
        playlists: [],
        playlist_tree: [],
        library_fresh: false,
        settings: { local_files_enabled: false, setup_completed: true },
      });
    }
    return Promise.resolve(null);
  });

  const fresh = await import("./state.svelte.js?local-restore-off");
  await fresh.initEvents();
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(fresh.settingsState.loaded).toBe(true);
  expect(fresh.appSettings.local_files_enabled).toBe(false);
  expect(fresh.route).toEqual({ name: "library", id: null, param: null });
  fresh.navigate("local");
  expect(fresh.route).toEqual({ name: "library", id: null, param: null });
});
