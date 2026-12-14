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

test("explicit navigation before session settles is not overwritten by stored route", () => {
  store.set("sr.last-route:alice", JSON.stringify({ name: "playlist", id: "old-pl", param: null, query: "" }));
  state.navigate("queue");
  state.applySession({ auth_state: "ready", username: "alice" });
  expect(state.route).toEqual({ name: "queue", id: null, param: null });
});
