import { afterEach, beforeEach, expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";
import { AI_DJ_ID } from "./dj.js";

installStateStub();
const {
  applyPlayback,
  applySession,
  mergePersonalizedPlaylists,
  navigate,
  route,
} = await import("./state.svelte.js");
const { playPlaylistById } = await import("./play.js");

let mock, requests;
beforeEach(() => {
  mock = installTauriMock();
  requests = mock.requests;
  applyPlayback({ ready: true, auth_state: "ready", username: "dj-user", playing: false });
});
afterEach(() => {
  applySession({ auth_state: "logged_out", username: null });
  mock.restore();
});

test("navigating to the AI DJ playlist ID opens the dedicated dj route", () => {
  navigate("playlist", AI_DJ_ID);
  expect(route.name).toBe("dj");
  expect(route.id).toBe(AI_DJ_ID);
});

test("playing the AI DJ card invokes play_dj without calling browse_playlist", async () => {
  const promise = playPlaylistById(AI_DJ_ID);
  expect(requests).toHaveLength(1);
  expect(requests[0].command).toBe("play_dj");
  requests[0].resolve(null);
  await promise;
});

test("mergePersonalizedPlaylists places DJ first in Made for you", () => {
  const merged = mergePersonalizedPlaylists([
    { id: "dm1", name: "Daily Mix 1", owner: "Spotify", owner_id: "spotify" },
  ]);
  expect(merged[0].id).toBe(AI_DJ_ID);
  expect(merged[0].name).toBe("DJ");
  expect(merged[1].id).toBe("dm1");
});
